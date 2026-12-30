// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Ordinary compiler-evidence audit of the selected workspace packages.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand};
use cargo_platform::Cfg;
use ohno::IntoAppError;

use crate::detect::Section;
use crate::doctests::Coverage;
use crate::edges::{Applicability, Declaration, Exclusion, Kind, Phase, Platforms, Resolution};
use crate::plan::{self, CheckEvidence, Packages};
use crate::{Check, Result, Workspace};

fn metadata(manifest: &Path) -> Result<Metadata> {
    MetadataCommand::new()
        .manifest_path(dunce::simplified(manifest))
        .features(cargo_metadata::CargoOpt::AllFeatures)
        .exec()
        .into_app_err("cannot resolve workspace dependency metadata")
}

fn inventory(workspace: &Workspace, packages: &Packages<'_>, selected: &BTreeSet<PathBuf>) -> Result<Vec<Declaration>> {
    let mut rows = Vec::new();
    for package in packages.metadata.workspace_packages() {
        let manifest = package.manifest_path.as_std_path();
        if !selected.contains(manifest) {
            continue;
        }
        let local = workspace
            .packages
            .iter()
            .find(|local| local.manifest_path == manifest)
            .ok_or_else(|| ohno::app_err!("selected package is not in the manifest inventory"))?;
        for declared in &local.declared {
            let kind = match declared.section {
                Section::Normal => Kind::Normal,
                Section::Development => Kind::Dev,
                Section::Build => Kind::Build,
            };
            let predicate = declared
                .target
                .as_deref()
                .map(str::parse::<cargo_platform::Platform>)
                .transpose()
                .into_app_err(format!("unsupported Cargo platform for {}", declared.name))?;
            let candidates: Vec<_> = package
                .dependencies
                .iter()
                .filter(|dependency| {
                    dependency.rename.as_ref().unwrap_or(&dependency.name) == &declared.name
                        && dependency.target == predicate
                        && from_cargo(dependency.kind) == Some(kind)
                })
                .collect();
            let [dependency] = candidates.as_slice() else {
                ohno::bail!(
                    "cannot bind declaration {} {:?} in {} to Cargo metadata",
                    declared.name,
                    kind,
                    manifest.display()
                );
            };
            if declared.optional && !dependency.optional {
                ohno::bail!("Cargo optionality differs for {} in {}", declared.name, manifest.display());
            }
            let exclusion = if declared.feature_referenced {
                Some(Exclusion::FeatureReference)
            } else if local.allowed.contains(&declared.name) {
                Some(Exclusion::PackageAllowed)
            } else if workspace.allowed.contains(&declared.name) {
                Some(Exclusion::WorkspaceAllowed)
            } else {
                None
            };
            let activators = if dependency.optional {
                // `dep:name` and `name/feature` activate the dependency. A weak `name?/feature`
                // only references it without activating it, so it is not an activator. See
                // https://doc.rust-lang.org/cargo/reference/features.html#dependency-features
                let direct = format!("dep:{}", declared.name);
                let forwarding = format!("{}/", declared.name);
                package
                    .features
                    .iter()
                    .filter(|(_, edges)| edges.iter().any(|edge| *edge == direct || edge.starts_with(&forwarding)))
                    .map(|(feature, _)| feature.clone())
                    .collect()
            } else {
                BTreeSet::new()
            };
            rows.push(Declaration {
                owner: packages.ids[&package.id.repr].clone(),
                manifest: plan::portable_path(packages.metadata.workspace_root.as_std_path(), manifest)
                    .unwrap_or_else(|_| manifest.display().to_string()),
                name: declared.name.clone(),
                kind,
                target: declared.target.clone(),
                package: dependency.name.clone(),
                optional: dependency.optional,
                activators,
                default_features: dependency.uses_default_features,
                features: dependency.features.iter().cloned().collect(),
                requirement: dependency.req.to_string(),
                exclusion,
                missing_lib: false,
            });
        }
    }
    rows.sort();
    Ok(rows)
}

fn from_cargo(kind: DependencyKind) -> Option<Kind> {
    match kind {
        DependencyKind::Normal => Some(Kind::Normal),
        DependencyKind::Development => Some(Kind::Dev),
        DependencyKind::Build => Some(Kind::Build),
        _ => None,
    }
}

fn is_linkable(target: &cargo_metadata::Target) -> bool {
    target.kind.iter().any(|kind| crate::edges::linkable(&kind.to_string()))
}

/// Resolve each declaration to its producer externs and mark the declarations Cargo passes no extern for.
fn resolutions(packages: &Packages<'_>, declarations: &mut [Declaration]) -> Result<Vec<Resolution>> {
    let resolve = packages
        .metadata
        .resolve
        .as_ref()
        .ok_or_else(|| ohno::app_err!("Cargo omitted the dependency resolution"))?;
    let mut rows = BTreeSet::new();
    for (index, declaration) in declarations.iter_mut().enumerate() {
        let owner = resolve
            .nodes
            .iter()
            .find(|node| packages.ids[&node.id.repr] == declaration.owner)
            .ok_or_else(|| ohno::app_err!("Cargo resolution omitted owner {}", declaration.owner))?;
        let predicate = declaration
            .target
            .as_deref()
            .map(str::parse::<cargo_platform::Platform>)
            .transpose()
            .into_app_err("invalid declaration platform")?;
        let sibling_renames: Vec<&str> = packages
            .metadata
            .packages
            .iter()
            .find(|package| package.id == owner.id)
            .map(|package| {
                package
                    .dependencies
                    .iter()
                    .filter(|dependency| from_cargo(dependency.kind) == Some(declaration.kind) && dependency.target == predicate)
                    .filter_map(|dependency| dependency.rename.as_deref())
                    .collect()
            })
            .unwrap_or_default();
        let renamed = sibling_renames.contains(&declaration.name.as_str());
        // Metadata resolves every feature and platform, so Cargo omits or ignores an edge only when the producer has no
        // linkable library. Only an edge under the declaration's own extern name is its evidence: a linkable producer
        // reached under another alias belongs to a different declaration.
        let mut linkable = false;
        for dependency in &owner.deps {
            let source = packages
                .metadata
                .packages
                .iter()
                .find(|pkg| pkg.id == dependency.pkg)
                .ok_or_else(|| ohno::app_err!("Cargo resolution omitted a producer package"))?;
            if source.name.as_str() != declaration.package
                || !dependency
                    .dep_kinds
                    .iter()
                    .any(|kind| from_cargo(kind.kind) == Some(declaration.kind) && kind.target == predicate)
            {
                continue;
            }
            let Some(alias) = source
                .targets
                .iter()
                .find(|target| is_linkable(target))
                .map(|target| target.name.replace('-', "_"))
            else {
                continue;
            };
            if renamed && dependency.name != declaration.name.replace('-', "_") {
                continue;
            }
            // An unrenamed declaration never owns an edge named after a sibling's rename, even when that sibling's
            // producer library carries the same name.
            if !renamed && (dependency.name != alias || sibling_renames.iter().any(|rename| rename.replace('-', "_") == dependency.name)) {
                continue;
            }
            linkable = true;
            rows.insert(Resolution {
                declaration: index,
                producer: packages.ids[&dependency.pkg.repr].clone(),
                alias: dependency.name.clone(),
            });
        }
        declaration.missing_lib = !linkable;
    }
    Ok(rows.into_iter().collect())
}

fn cargo() -> Command {
    Command::new(crate::doctests::selected_cargo(|key| std::env::var_os(key)))
}

fn cargo_config(mut cargo: Command) -> Result<serde_json::Value> {
    decode_config(&plan::run(
        cargo.args(["-Z", "unstable-options", "config", "get", "--format=json"]),
        "effective Cargo config",
    )?)
}

fn decode_config(output: &[u8]) -> Result<serde_json::Value> {
    serde_json::from_slice(output).into_app_err("cannot decode effective Cargo config")
}

/// Rejects effective Cargo configuration, as reported by `cargo`, that ordinary checking cannot honor.
fn validate_ordinary_config(cargo: Command) -> Result<()> {
    crate::evidence::ensure_no_configured_workspace_wrapper()?;
    check_ordinary_config(&cargo_config(cargo)?)
}

fn check_ordinary_config(config: &serde_json::Value) -> Result<()> {
    // #[gamma::skip(collection.reverse_array, reason = "the keys are only tested with any(), which is independent of order", tag = "equivalent")]
    if config["build"].get("rustc-workspace-wrapper").is_some()
        || ["RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"]
            .iter()
            .any(|key| config["env"].get(key).is_some())
    {
        ohno::bail!(
            "effective Cargo files configure a workspace rustc wrapper; cargo-unused-deps cannot safely interpose without bypassing it"
        );
    }
    if config["build"]["target"].as_array().is_some_and(|targets| targets.len() != 1) {
        ohno::bail!("ordinary dependency checking supports at most one explicit Cargo build target");
    }
    for field in ["rustc", "rustdoc"] {
        if config["build"].get(field).is_some() {
            ohno::bail!("cannot bind the doctest compiler to Cargo build.{field}; use RUSTC or RUSTDOC instead");
        }
    }
    Ok(())
}

pub(super) fn parse_probe_cfg(lines: &[String]) -> Result<Vec<Cfg>> {
    if lines.is_empty() {
        ohno::bail!("Cargo compiler cfg probe returned no cfg");
    }
    lines
        .iter()
        .map(|line| line.parse::<Cfg>().into_app_err("unsupported rustc cfg"))
        .collect()
}

/// Audit the selected `workspace` packages through the real Cargo after rejecting unsupported Cargo configuration.
///
/// Returns `Ok(true)` when at least one dependency problem was found and reported on stderr (the run must fail), and
/// `Ok(false)` when the audit is clean and its clean summary was printed. Audit failures are returned as errors.
pub(super) fn run_native(
    manifest: &Path,
    flags: &[OsString],
    workspace: &Workspace,
    selected_paths: &BTreeSet<PathBuf>,
    checks: &[Check],
) -> Result<bool> {
    validate_ordinary_config(cargo())?;
    audit_native(manifest, flags, workspace, selected_paths, checks, std::env::current_exe)
}

/// Audit `manifest` through the real Cargo, with this checker resolved by `current_exe` as its compiler wrapper.
fn audit_native(
    manifest: &Path,
    flags: &[OsString],
    workspace: &Workspace,
    selected_paths: &BTreeSet<PathBuf>,
    checks: &[Check],
    current_exe: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<bool> {
    let cargo = metadata(manifest)?;
    let executable = current_exe().into_app_err("cannot resolve checker executable")?;
    let recipe = plan::Recipe {
        manifest,
        selectors: flags,
        executable: &executable,
    };
    audit_with(
        &cargo,
        workspace,
        selected_paths,
        checks,
        |target, packages, selected, app, phase| plan::check(&recipe, target, packages, selected, app, phase),
        |packages, candidates, app, pending| {
            crate::doctests::collect(&recipe, workspace, packages, candidates, app, pending, |key| std::env::var_os(key))
        },
        &mut std::io::stdout(),
    )
}

/// Audit the selected packages of `cargo` with injected compiler checks, doctest collection and output.
///
/// Returns `Ok(true)` when at least one dependency problem was found and reported on stderr (the run must fail), and
/// `Ok(false)` when nothing was found, after writing the clean summary to `out`.
fn audit_with(
    cargo: &Metadata,
    workspace: &Workspace,
    selected_paths: &BTreeSet<PathBuf>,
    checks: &[Check],
    mut check: impl FnMut(&Path, &Packages<'_>, &BTreeSet<String>, &Applicability<'_>, Phase) -> Result<(CheckEvidence, Platforms)>,
    collect: impl FnOnce(&Packages<'_>, &BTreeSet<String>, &Applicability<'_>, &BTreeSet<usize>) -> Result<(Vec<Coverage>, BTreeSet<usize>)>,
    out: &mut impl Write,
) -> Result<bool> {
    let packages = Packages::new(cargo);
    let selected = cargo
        .workspace_packages()
        .into_iter()
        .filter(|package| selected_paths.contains(package.manifest_path.as_std_path()))
        .map(|package| packages.ids[&package.id.repr].clone())
        .collect::<BTreeSet<_>>();
    if selected.is_empty() || selected.len() != selected_paths.len() {
        ohno::bail!("compiler evidence needs a nonempty, unchanged package selection");
    }
    let mut declarations = inventory(workspace, &packages, selected_paths)?;
    let resolve = resolutions(&packages, &mut declarations)?;
    let app = Applicability {
        declarations: &declarations,
        resolve: &resolve,
        platforms: None,
    };
    let mut phases = Vec::new();
    for (phase, directory) in [(Phase::Plain, "plain"), (Phase::AllTargets, "all-targets")] {
        let target = workspace.evidence_target_dir.path().join(directory);
        phases.push(check(&target, &packages, &selected, &app, phase)?);
    }
    let pending = crate::verdict::native_doctest_candidates(&app, &phases, checks);
    let doc_candidates = pending.iter().map(|index| declarations[*index].owner.clone()).collect();
    let (docs, active) = collect(&packages, &doc_candidates, &app, &pending)?;
    let failed = crate::verdict::judge_ordinary(&app, &phases, &docs, active, checks)?;
    if !failed {
        writeln!(
            out,
            "No selected dependency problems found in {} package(s) for Cargo's configured scope.",
            selected.len()
        )
        .into_app_err("cannot report the audit result")?;
    }
    Ok(failed)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::detect::Declared;
    use crate::verdict;

    #[test]
    fn probe_cfg_requires_rustc_output() {
        assert!(parse_probe_cfg(&[]).unwrap_err().to_string().contains("returned no cfg"));
        let cfg = ["debug_assertions".into(), "target_os=\"windows\"".into()];
        assert_eq!(parse_probe_cfg(&cfg).unwrap().len(), 2);
        let invalid = ["debug_assertions".into(), "cfg(".into()];
        assert!(parse_probe_cfg(&invalid).unwrap_err().to_string().contains("unsupported rustc cfg"));
    }

    const APP: &str = "path:Cargo.toml#app@0.1.0";

    fn package_json(root: &Path, name: &str, dir: &str, (kind, lib): (&str, &str), dependencies: &[Value], features: &Value) -> Value {
        let base = if dir.is_empty() { root.to_path_buf() } else { root.join(dir) };
        json!({
            "name": name, "version": "0.1.0", "id": name, "license": null, "license_file": null, "description": null,
            "source": null, "dependencies": dependencies, "features": features,
            "targets": [{
                "kind": [kind], "crate_types": [kind], "name": lib, "src_path": base.join("src").join("lib.rs"),
                "edition": "2021", "doc": true, "doctest": false, "test": true, "required-features": []
            }],
            "manifest_path": base.join("Cargo.toml"), "metadata": {}, "publish": null, "authors": [], "categories": [],
            "keywords": [], "readme": null, "repository": null, "homepage": null, "documentation": null,
            "edition": "2021", "links": null, "default_run": null, "rust_version": null
        })
    }

    fn dependency(name: &str, kind: Option<&str>, target: Option<&str>) -> Value {
        json!({
            "name": name, "source": null, "req": "^1", "kind": kind, "optional": false, "uses_default_features": true,
            "features": [], "target": target, "rename": null, "registry": null, "path": null
        })
    }

    fn node_dep(name: &str, pkg: &str, kinds: &Value) -> Value {
        json!({"name": name, "pkg": pkg, "dep_kinds": kinds})
    }

    /// The resolved `app` node: `serde2` and `other_alias` reach real producers under names
    /// that do not match their declarations, and `cc` and `opt` only under another platform or kind.
    fn app_node(deps: &[Value]) -> Value {
        json!({"root": null, "nodes": [{"id": "app", "dependencies": [], "features": [], "deps": deps}]})
    }

    fn resolved_app() -> Value {
        let normal = json!([{"kind": null, "target": null}]);
        app_node(&[
            node_dep(
                "serde",
                "serde",
                &json!([{"kind": null, "target": null}, {"kind": "dev", "target": null}]),
            ),
            node_dep("serde2", "serde", &normal),
            node_dep("log", "log", &json!([{"kind": "dev", "target": "cfg(unix)"}])),
            node_dep("cc", "cc", &json!([{"kind": "build", "target": "cfg(windows)"}])),
            node_dep("nolib", "nolib", &json!([{"kind": "build", "target": null}])),
            node_dep("opt", "opt", &json!([{"kind": "dev", "target": null}])),
            node_dep("alias", "real-name", &normal),
            node_dep("other_alias", "real-name", &normal),
        ])
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        metadata: Metadata,
    }

    impl Fixture {
        /// Workspace members `app` and `other`, with path producers under `vendor/`.
        fn new(resolve: &Value) -> Self {
            Self::with(resolve, |_, _, _| {})
        }

        /// Like [`Fixture::new`], with `extend` adding `app` dependencies and producer packages.
        fn with(resolve: &Value, extend: impl FnOnce(&Path, &mut Vec<Value>, &mut Vec<Value>)) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap();
            let mut normal = dependency("serde", None, None);
            normal["req"] = json!("^1.0");
            normal["uses_default_features"] = json!(false);
            normal["features"] = json!(["derive"]);
            let mut optional = dependency("opt", None, None);
            optional["optional"] = json!(true);
            let mut renamed = dependency("real-name", None, None);
            renamed["rename"] = json!("alias");
            let mut app_dependencies = vec![
                normal,
                dependency("serde", Some("dev"), None),
                dependency("log", Some("dev"), Some("cfg(unix)")),
                dependency("log", Some("dev"), Some("cfg(windows)")),
                dependency("cc", Some("build"), None),
                dependency("nolib", Some("build"), None),
                optional,
                renamed,
            ];
            let features = json!({"default": [], "extra": ["dep:opt"], "fwd": ["opt/std"], "other": ["serde/std"]});
            let vendor = |name: &str, kind: &str| package_json(&root, name, &format!("vendor/{name}"), (kind, name), &[], &json!({}));
            let mut producers = vec![
                vendor("serde", "rlib"),
                vendor("log", "proc-macro"),
                vendor("cc", "lib"),
                vendor("nolib", "bin"),
                vendor("opt", "lib"),
                vendor("real-name", "lib"),
            ];
            extend(&root, &mut app_dependencies, &mut producers);
            let mut packages = vec![
                package_json(&root, "app", "", ("lib", "app"), &app_dependencies, &features),
                package_json(
                    &root,
                    "other",
                    "other",
                    ("lib", "other"),
                    &[dependency("serde", None, None)],
                    &json!({}),
                ),
            ];
            packages.extend(producers);
            let metadata = serde_json::from_value(json!({
                "workspace_members": ["app", "other"], "workspace_default_members": [], "packages": packages,
                "resolve": resolve, "target_directory": root.join("target"), "workspace_root": root, "version": 1,
                "metadata": {}
            }))
            .expect("the synthetic metadata follows Cargo's JSON format");
            Self { _dir: dir, root, metadata }
        }

        fn workspace(&self, declared: Vec<Declared>) -> Workspace {
            Workspace {
                packages: vec![verdict::Package {
                    name: "app".into(),
                    version: "0.1.0".into(),
                    manifest_path: self.root.join("Cargo.toml"),
                    declared,
                    allowed: BTreeSet::from(["cc".into(), "opt".into()]),
                }],
                allowed: BTreeSet::from(["opt".into(), "alias".into()]),
                evidence_target_dir: tempfile::tempdir().unwrap(),
            }
        }

        fn selected(&self, dirs: &[&str]) -> BTreeSet<PathBuf> {
            dirs.iter().map(|dir| self.root.join(dir).join("Cargo.toml")).collect()
        }

        fn inventory(&self, declared: Vec<Declared>, selected: &[&str]) -> Result<Vec<Declaration>> {
            inventory(&self.workspace(declared), &Packages::new(&self.metadata), &self.selected(selected))
        }

        fn resolutions(&self, declarations: &mut [Declaration]) -> Result<Vec<Resolution>> {
            resolutions(&Packages::new(&self.metadata), declarations)
        }
    }

    fn declared(name: &str, section: Section, target: Option<&str>) -> Declared {
        Declared {
            name: name.into(),
            section,
            target: target.map(Into::into),
            optional: false,
            feature_referenced: false,
        }
    }

    fn app_declared() -> Vec<Declared> {
        let mut cc = declared("cc", Section::Build, None);
        cc.feature_referenced = true;
        let mut opt = declared("opt", Section::Normal, None);
        opt.optional = true;
        vec![
            declared("serde", Section::Development, None),
            declared("serde", Section::Normal, None),
            declared("log", Section::Development, Some("cfg(unix)")),
            opt,
            cc,
            declared("nolib", Section::Build, None),
            declared("alias", Section::Normal, None),
        ]
    }

    fn row(name: &str, kind: Kind, target: Option<&str>, package: &str) -> Declaration {
        Declaration {
            owner: APP.into(),
            manifest: "Cargo.toml".into(),
            name: name.into(),
            kind,
            target: target.map(Into::into),
            package: package.into(),
            optional: false,
            activators: BTreeSet::new(),
            default_features: true,
            features: BTreeSet::new(),
            requirement: "^1".into(),
            exclusion: None,
            missing_lib: false,
        }
    }

    #[test]
    fn inventory_binds_selected_declarations_to_their_cargo_dependency() {
        let fixture = Fixture::new(&Value::Null);
        let mut normal = row("serde", Kind::Normal, None, "serde");
        normal.default_features = false;
        normal.features = BTreeSet::from(["derive".into()]);
        normal.requirement = "^1.0".into();
        let mut cc = row("cc", Kind::Build, None, "cc");
        cc.exclusion = Some(Exclusion::FeatureReference);
        let mut opt = row("opt", Kind::Normal, None, "opt");
        opt.optional = true;
        opt.activators = BTreeSet::from(["extra".into(), "fwd".into()]);
        opt.exclusion = Some(Exclusion::PackageAllowed);
        let mut alias = row("alias", Kind::Normal, None, "real-name");
        alias.exclusion = Some(Exclusion::WorkspaceAllowed);
        let mut expected = vec![
            normal,
            row("serde", Kind::Dev, None, "serde"),
            row("log", Kind::Dev, Some("cfg(unix)"), "log"),
            opt,
            cc,
            row("nolib", Kind::Build, None, "nolib"),
            alias,
        ];
        expected.sort();

        assert_eq!(fixture.inventory(app_declared(), &[""]).unwrap(), expected);
    }

    #[test]
    fn declarations_resolved_to_no_linkable_library_expect_no_extern() {
        // Cargo leaves bin-only producers out of the resolve, and may leave them out of the metadata packages too;
        // it resolves static-only producers but passes them no extern.
        let normal = json!([{"kind": null, "target": null}]);
        let resolve = app_node(&[
            node_dep("nolib", "nolib", &json!([{"kind": "build", "target": null}])),
            node_dep("st", "st", &normal),
            node_dep("mixed", "mixed", &normal),
            node_dep("wrong", "real-name", &normal),
            node_dep("serde", "serde", &normal),
        ]);
        let fixture = Fixture::with(&resolve, |root, dependencies, producers| {
            for name in ["absent", "st", "mixed"] {
                dependencies.push(dependency(name, None, None));
            }
            producers.push(package_json(root, "st", "vendor/st", ("staticlib", "st"), &[], &json!({})));
            let mut mixed = package_json(root, "mixed", "vendor/mixed", ("staticlib", "mixed"), &[], &json!({}));
            mixed["targets"][0]["kind"] = json!(["staticlib", "rlib"]);
            producers.push(mixed);
        });
        let declared = ["nolib", "absent", "st", "mixed", "alias", "serde"]
            .map(|name| declared(name, if name == "nolib" { Section::Build } else { Section::Normal }, None));
        let mut declarations = fixture.inventory(declared.to_vec(), &[""]).unwrap();
        let resolve = fixture.resolutions(&mut declarations).unwrap();

        let missing: Vec<_> = declarations.iter().map(|row| (row.name.as_str(), row.missing_lib)).collect();
        // `alias` reaches a linkable producer only under another declaration's extern name, so none is its own.
        assert_eq!(
            missing,
            [
                ("absent", true),
                ("alias", true),
                ("mixed", false),
                ("nolib", true),
                ("serde", false),
                ("st", true)
            ]
        );
        let producers: Vec<_> = resolve.iter().map(|row| (row.declaration, row.alias.as_str())).collect();
        assert_eq!(producers, [(2, "mixed"), (4, "serde")]);
    }

    #[test]
    fn linkability_is_judged_from_the_declarations_own_alias() {
        // `tool` renames a binary-only `helper`, which Cargo leaves out of the resolve; `library` renames a
        // library-bearing `helper`. The library edge must not make `tool` expect an extern.
        let resolve = app_node(&[node_dep("library", "helper2", &json!([{"kind": null, "target": null}]))]);
        let fixture = Fixture::with(&resolve, |root, dependencies, producers| {
            for rename in ["tool", "library"] {
                let mut renamed = dependency("helper", None, None);
                renamed["rename"] = json!(rename);
                dependencies.push(renamed);
            }
            for (id, kind) in [("helper1", "bin"), ("helper2", "lib")] {
                let mut helper = package_json(root, "helper", &format!("vendor/{id}"), (kind, "helper"), &[], &json!({}));
                helper["id"] = json!(id);
                producers.push(helper);
            }
        });
        let declared = ["tool", "library"].map(|name| declared(name, Section::Normal, None));
        let mut declarations = fixture.inventory(declared.to_vec(), &[""]).unwrap();

        assert_eq!(
            fixture.resolutions(&mut declarations).unwrap(),
            [Resolution {
                declaration: 0,
                producer: producer("helper2", "helper"),
                alias: "library".into(),
            }]
        );
        let missing: Vec<_> = declarations.iter().map(|row| (row.name.as_str(), row.missing_lib)).collect();
        assert_eq!(missing, [("library", false), ("tool", true)]);
    }

    #[test]
    fn unrenamed_declarations_leave_edges_named_after_a_sibling_rename_alone() {
        // `helper` and `helper-v2 = { package = "helper" }` resolve two `helper` versions; the second one's library
        // is also named `helper_v2`, so only the rename tells its edge apart.
        let normal = json!([{"kind": null, "target": null}]);
        let resolve = app_node(&[node_dep("helper", "helper1", &normal), node_dep("helper_v2", "helper2", &normal)]);
        let fixture = Fixture::with(&resolve, |root, dependencies, producers| {
            dependencies.push(dependency("helper", None, None));
            let mut renamed = dependency("helper", None, None);
            renamed["rename"] = json!("helper-v2");
            dependencies.push(renamed);
            for (id, lib) in [("helper1", "helper"), ("helper2", "helper_v2")] {
                let mut helper = package_json(root, "helper", &format!("vendor/{id}"), ("lib", lib), &[], &json!({}));
                helper["id"] = json!(id);
                producers.push(helper);
            }
        });
        let declared = ["helper", "helper-v2"].map(|name| declared(name, Section::Normal, None));
        let mut declarations = fixture.inventory(declared.to_vec(), &[""]).unwrap();

        assert_eq!(
            fixture.resolutions(&mut declarations).unwrap(),
            [
                Resolution {
                    declaration: 0,
                    producer: producer("helper1", "helper"),
                    alias: "helper".into(),
                },
                Resolution {
                    declaration: 1,
                    producer: producer("helper2", "helper"),
                    alias: "helper_v2".into(),
                },
            ]
        );
    }

    #[test]
    fn inventory_rejects_declarations_cargo_metadata_cannot_confirm() {
        let fixture = Fixture::new(&Value::Null);
        let error = |declared: Vec<Declared>, selected: &[&str]| fixture.inventory(declared, selected).unwrap_err().to_string();

        assert!(error(Vec::new(), &["", "other"]).contains("selected package is not in the manifest inventory"));
        assert!(error(vec![declared("missing", Section::Normal, None)], &[""]).contains("cannot bind declaration missing Normal in"));
        let mut optional = declared("serde", Section::Normal, None);
        optional.optional = true;
        assert!(error(vec![optional], &[""]).contains("Cargo optionality differs for serde in"));
        assert!(error(vec![declared("broken", Section::Normal, Some("cfg("))], &[""]).contains("unsupported Cargo platform for broken"));
    }

    #[test]
    fn inventory_reports_members_outside_the_workspace_root_by_absolute_manifest() {
        // `package.workspace` lets a member live outside the workspace root; its manifest is reported by absolute path.
        let mut outside = Fixture::new(&Value::Null);
        outside.metadata.workspace_root = outside.metadata.workspace_root.join("root");
        let rows = outside.inventory(app_declared(), &[""]).unwrap();
        let absolute = outside.root.join("Cargo.toml").display().to_string();
        assert_eq!(rows.len(), app_declared().len());
        assert!(rows.iter().all(|row| row.manifest == absolute), "{absolute}");
    }

    #[test]
    fn resolutions_follow_the_declared_kind_platform_and_extern_name() {
        let fixture = Fixture::new(&resolved_app());
        let mut declarations = fixture.inventory(app_declared(), &[""]).unwrap();
        let names: Vec<_> = declarations.iter().map(|row| (row.name.as_str(), row.kind)).collect();
        assert_eq!(
            names,
            [
                ("alias", Kind::Normal),
                ("cc", Kind::Build),
                ("log", Kind::Dev),
                ("nolib", Kind::Build),
                ("opt", Kind::Normal),
                ("serde", Kind::Normal),
                ("serde", Kind::Dev)
            ]
        );
        let resolution = |declaration, producer: &str, alias: &str| Resolution {
            declaration,
            producer: format!("path:vendor/{producer}/Cargo.toml#{producer}@0.1.0"),
            alias: alias.into(),
        };

        assert_eq!(
            fixture.resolutions(&mut declarations).unwrap(),
            [
                resolution(0, "real-name", "alias"),
                resolution(2, "log", "log"),
                resolution(5, "serde", "serde"),
                resolution(6, "serde", "serde"),
            ]
        );
        // `cc` and `opt` resolve only under another platform or kind, and `nolib` is a binary.
        let missing: Vec<_> = declarations.iter().map(|row| row.missing_lib).collect();
        assert_eq!(missing, [false, true, false, true, true, false, false]);
    }

    #[test]
    fn resolutions_require_cargo_to_resolve_every_owner_and_producer() {
        let serde = [row("serde", Kind::Normal, None, "serde")];
        let error = |resolve: &Value, declarations: &[Declaration]| {
            Fixture::new(resolve)
                .resolutions(&mut declarations.to_vec())
                .unwrap_err()
                .to_string()
        };

        assert!(error(&Value::Null, &serde).contains("Cargo omitted the dependency resolution"));
        assert!(error(&json!({"root": null, "nodes": []}), &serde).contains(&format!("Cargo resolution omitted owner {APP}")));
        let ghost = app_node(&[node_dep("ghost", "ghost", &json!([{"kind": null, "target": null}]))]);
        assert!(error(&ghost, &serde).contains("Cargo resolution omitted a producer package"));
        let broken = [row("serde", Kind::Normal, Some("cfg("), "serde")];
        assert!(error(&resolved_app(), &broken).contains("invalid declaration platform"));
    }

    fn producer(dir: &str, name: &str) -> String {
        format!("path:vendor/{dir}/Cargo.toml#{name}@0.1.0")
    }

    #[test]
    fn resolutions_keep_searching_past_nodes_that_do_not_produce_the_declaration() {
        let normal = json!([{"kind": null, "target": null}]);
        let resolve = app_node(&[
            node_dep("serde2", "serde", &normal),
            node_dep(
                "serde",
                "serde",
                &json!([{"kind": null, "target": null}, {"kind": "dev", "target": null}]),
            ),
            node_dep("other_alias", "real-name", &normal),
            node_dep("alias", "real-name", &normal),
            node_dep("log", "log", &json!([{"kind": "dev", "target": "cfg(unix)"}])),
            node_dep("nolib", "nolib", &json!([{"kind": "build", "target": null}])),
            node_dep("nolib", "nolib2", &json!([{"kind": "build", "target": null}])),
        ]);
        let fixture = Fixture::with(&resolve, |root, _, producers| {
            let mut library = package_json(root, "nolib", "vendor/nolib2", ("lib", "nolib"), &[], &json!({}));
            library["id"] = json!("nolib2");
            producers.push(library);
        });
        let mut declarations = fixture.inventory(app_declared(), &[""]).unwrap();
        let resolution = |declaration, producer: String, alias: &str| Resolution {
            declaration,
            producer,
            alias: alias.into(),
        };

        assert_eq!(
            fixture.resolutions(&mut declarations).unwrap(),
            [
                resolution(0, producer("real-name", "real-name"), "alias"),
                resolution(2, producer("log", "log"), "log"),
                resolution(3, producer("nolib2", "nolib"), "nolib"),
                resolution(5, producer("serde", "serde"), "serde"),
                resolution(6, producer("serde", "serde"), "serde"),
            ]
        );
        // A binary-only candidate does not hide the library-bearing package Cargo also resolved.
        assert!(!declarations[3].missing_lib);
    }

    #[test]
    fn unrenamed_declarations_resolve_under_the_producer_library_name() {
        let normal = json!([{"kind": null, "target": null}]);
        let resolve = app_node(&[
            node_dep("my_dep", "my-dep", &normal),
            node_dep("plain_lib", "plain", &normal),
            node_dep("my_alias", "real-name", &normal),
        ]);
        let fixture = Fixture::with(&resolve, |root, dependencies, producers| {
            dependencies.push(dependency("my-dep", None, None));
            dependencies.push(dependency("plain", None, None));
            // Renames to `plain` for another kind or platform do not make the normal `plain` a rename.
            for (kind, target) in [(Some("dev"), None), (None, Some("cfg(unix)"))] {
                let mut renamed = dependency("real-name", kind, target);
                renamed["rename"] = json!("plain");
                dependencies.push(renamed);
            }
            // A hyphenated rename reaches the compiler under its underscored extern name.
            let mut hyphenated = dependency("real-name", None, None);
            hyphenated["rename"] = json!("my-alias");
            dependencies.push(hyphenated);
            producers.push(package_json(root, "my-dep", "vendor/my-dep", ("lib", "my-dep"), &[], &json!({})));
            producers.push(package_json(root, "plain", "vendor/plain", ("lib", "plain_lib"), &[], &json!({})));
        });
        let declared = vec![
            declared("my-dep", Section::Normal, None),
            declared("plain", Section::Normal, None),
            declared("my-alias", Section::Normal, None),
        ];
        let mut declarations = fixture.inventory(declared, &[""]).unwrap();

        assert_eq!(
            fixture.resolutions(&mut declarations).unwrap(),
            [
                Resolution {
                    declaration: 0,
                    producer: producer("real-name", "real-name"),
                    alias: "my_alias".into(),
                },
                Resolution {
                    declaration: 1,
                    producer: producer("my-dep", "my-dep"),
                    alias: "my_dep".into(),
                },
                Resolution {
                    declaration: 2,
                    producer: producer("plain", "plain"),
                    alias: "plain_lib".into(),
                },
            ]
        );
    }

    #[test]
    fn ordinary_checks_reject_cargo_config_that_bypasses_or_widens_compiler_interposition() {
        let error = |config: Value| check_ordinary_config(&config).unwrap_err().to_string();
        let wrapper = "configure a workspace rustc wrapper";

        check_ordinary_config(&json!({})).unwrap();
        check_ordinary_config(&json!({"build": {"target": ["x86_64-unknown-linux-gnu"]}, "env": {"RUSTC_WRAPPER": "sccache"}})).unwrap();
        assert!(error(json!({"build": {"rustc-workspace-wrapper": "w"}})).contains(wrapper));
        assert!(error(json!({"env": {"RUSTC_WORKSPACE_WRAPPER": "w"}})).contains(wrapper));
        assert!(error(json!({"env": {"CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER": "w"}})).contains(wrapper));
        for targets in [json!([]), json!(["a", "b"])] {
            assert!(error(json!({"build": {"target": targets}})).contains("at most one explicit Cargo build target"));
        }
        assert!(error(json!({"build": {"rustc": "r"}})).contains("Cargo build.rustc;"));
        assert!(error(json!({"build": {"rustdoc": "d"}})).contains("Cargo build.rustdoc;"));
        assert!(error(json!({"build": {"rustc": "r", "rustdoc": "d"}})).contains("Cargo build.rustc;"));
    }

    #[test]
    fn effective_cargo_config_must_decode_as_json() {
        assert_eq!(
            decode_config(br#"{"build": {"target": ["t"]}}"#).unwrap(),
            json!({"build": {"target": ["t"]}})
        );
        let error = decode_config(b"not json").unwrap_err().to_string();
        assert!(error.contains("cannot decode effective Cargo config"), "{error}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes")]
    fn native_audits_report_cargo_and_checker_setup_failures() {
        let dir = tempfile::tempdir().unwrap();
        let error = validate_ordinary_config(Command::new(dir.path().join("no-such-cargo")))
            .unwrap_err()
            .to_string();
        assert!(error.contains("could not run effective Cargo config"), "{error}");

        let workspace = Workspace {
            packages: Vec::new(),
            allowed: BTreeSet::new(),
            evidence_target_dir: tempfile::tempdir().unwrap(),
        };
        let audit = |manifest: &Path, current_exe: fn() -> std::io::Result<PathBuf>| {
            audit_native(manifest, &[], &workspace, &BTreeSet::new(), &[], current_exe)
                .unwrap_err()
                .to_string()
        };
        let error = audit(&dir.path().join("Cargo.toml"), || Ok(PathBuf::from("checker")));
        assert!(error.contains("cannot resolve workspace dependency metadata"), "{error}");

        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src").join("lib.rs"), "").unwrap();
        let error = audit(&dir.path().join("Cargo.toml"), || Err(std::io::Error::other("no executable")));
        assert!(error.contains("cannot resolve checker executable"), "{error}");
    }

    type CheckCall = (Phase, PathBuf, BTreeSet<String>);
    type Collected = (BTreeSet<String>, BTreeSet<usize>);

    fn host() -> Platforms {
        Platforms::from([(
            None,
            crate::edges::PlatformContext {
                tuple: "x86_64-unknown-linux-gnu".into(),
                cfg: Vec::new(),
            },
        )])
    }

    fn no_evidence(phase: Phase, platforms: Platforms) -> (CheckEvidence, Platforms) {
        let evidence = CheckEvidence {
            phase,
            expected: Vec::new(),
            harnesses: Vec::new(),
            observed: Vec::new(),
        };
        (evidence, platforms)
    }

    /// Audits `selected` of `fixture` with compiler checks and doctests that observe nothing.
    fn audit(
        fixture: &Fixture,
        workspace: &Workspace,
        selected: &[&str],
        checks: &[Check],
        out: &mut impl Write,
    ) -> (Result<bool>, Vec<CheckCall>, Vec<Collected>) {
        let mut calls = Vec::new();
        let mut collected = Vec::new();
        let result = audit_with(
            &fixture.metadata,
            workspace,
            &fixture.selected(selected),
            checks,
            |target, _, selected, _, phase| {
                calls.push((phase, target.to_path_buf(), selected.clone()));
                Ok(no_evidence(phase, host()))
            },
            |_, candidates, _, pending| {
                collected.push((candidates.clone(), pending.clone()));
                Ok((Vec::new(), BTreeSet::new()))
            },
            out,
        );
        (result, calls, collected)
    }

    #[test]
    fn audit_with_checks_each_phase_in_its_own_directory_and_reports_a_clean_result() {
        let fixture = Fixture::new(&resolved_app());
        let workspace = fixture.workspace(vec![declared("serde", Section::Normal, None)]);
        let mut out = Vec::new();

        let (result, calls, collected) = audit(&fixture, &workspace, &[""], &[Check::Misplaced], &mut out);

        assert!(!result.unwrap());
        let evidence = workspace.evidence_target_dir.path();
        let app = BTreeSet::from([APP.to_owned()]);
        assert_eq!(
            calls,
            [
                (Phase::Plain, evidence.join("plain"), app.clone()),
                (Phase::AllTargets, evidence.join("all-targets"), app.clone()),
            ]
        );
        // The resolved but unobserved `serde` row is the only doctest candidate.
        assert_eq!(collected, [(app, BTreeSet::from([0]))]);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "No selected dependency problems found in 1 package(s) for Cargo's configured scope.\n"
        );
    }

    #[test]
    fn audit_with_reports_findings_without_the_clean_summary() {
        let fixture = Fixture::new(&resolved_app());
        let workspace = fixture.workspace(vec![declared("serde", Section::Normal, None)]);
        let mut out = Vec::new();

        let (result, _, _) = audit(&fixture, &workspace, &[""], &[Check::Unused], &mut out);

        assert!(result.unwrap());
        assert_eq!(String::from_utf8(out).unwrap(), "");
    }

    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn audit_with_rejects_changed_selections_and_propagates_every_failure() {
        let fixture = Fixture::new(&resolved_app());
        let serde = || fixture.workspace(vec![declared("serde", Section::Normal, None)]);
        let error = |workspace: &Workspace, selected: &[&str]| {
            let (result, calls, _) = audit(&fixture, workspace, selected, &[Check::Unused], &mut Vec::new());
            assert_eq!(calls.len(), 0);
            result.unwrap_err().to_string()
        };
        let selection = "nonempty, unchanged package selection";

        assert!(error(&serde(), &[]).contains(selection));
        assert!(error(&serde(), &["", "vendor/serde"]).contains(selection));
        assert!(
            error(&fixture.workspace(vec![declared("missing", Section::Normal, None)]), &[""]).contains("cannot bind declaration missing")
        );
        let unresolved = Fixture::new(&Value::Null);
        let (result, ..) = audit(
            &unresolved,
            &unresolved.workspace(Vec::new()),
            &[""],
            &[Check::Unused],
            &mut Vec::new(),
        );
        assert!(result.unwrap_err().to_string().contains("Cargo omitted the dependency resolution"));

        let workspace = serde();
        let failing = |check: bool| {
            audit_with(
                &fixture.metadata,
                &workspace,
                &fixture.selected(&[""]),
                &[Check::Unused],
                |_, _, _, _, phase| {
                    if check {
                        Err(ohno::app_err!("check failed"))
                    } else {
                        Ok(no_evidence(phase, host()))
                    }
                },
                |_, _, _, _| Err(ohno::app_err!("doctests failed")),
                &mut Vec::new(),
            )
            .unwrap_err()
            .to_string()
        };
        assert!(failing(true).contains("check failed"));
        assert!(failing(false).contains("doctests failed"));

        // A build dependency is judged against the probed host platform, which these checks omit.
        let build = fixture.workspace(vec![declared("nolib", Section::Build, None)]);
        let unprobed = audit_with(
            &fixture.metadata,
            &build,
            &fixture.selected(&[""]),
            &[Check::Unused],
            |_, _, _, _, phase| Ok(no_evidence(phase, Platforms::new())),
            |_, _, _, _| Ok((Vec::new(), BTreeSet::new())),
            &mut Vec::new(),
        );
        assert!(unprobed.unwrap_err().to_string().contains("missing Cargo compiler cfg probe"));

        let (result, ..) = audit(&fixture, &serde(), &[""], &[Check::Misplaced], &mut Closed);
        assert!(result.unwrap_err().to_string().contains("cannot report the audit result"));
    }
}
