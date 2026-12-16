// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Ordinary compiler-evidence audit of the selected workspace packages.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand};
use cargo_platform::Cfg;
use ohno::IntoAppError;

use crate::detect::Section;
use crate::edges::{Applicability, Declaration, Exclusion, Kind, Phase, Resolution};
use crate::plan::{self, Packages};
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
                manifest: plan::portable_path(packages.metadata.workspace_root.as_std_path(), manifest)?,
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

fn resolutions(packages: &Packages<'_>, declarations: &[Declaration]) -> Result<Vec<Resolution>> {
    let resolve = packages
        .metadata
        .resolve
        .as_ref()
        .ok_or_else(|| ohno::app_err!("Cargo omitted the dependency resolution"))?;
    let mut rows = BTreeSet::new();
    for (index, declaration) in declarations.iter().enumerate() {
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
        let renamed = packages
            .metadata
            .packages
            .iter()
            .find(|package| package.id == owner.id)
            .is_some_and(|package| {
                package.dependencies.iter().any(|dependency| {
                    dependency.rename.as_deref() == Some(declaration.name.as_str())
                        && from_cargo(dependency.kind) == Some(declaration.kind)
                        && dependency.target == predicate
                })
            });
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
            if renamed && dependency.name != declaration.name.replace('-', "_") {
                continue;
            }
            let Some(alias) = source
                .targets
                .iter()
                .find(|target| {
                    target.kind.iter().any(|kind| {
                        matches!(
                            kind.to_string().as_str(),
                            "lib" | "rlib" | "dylib" | "proc-macro" | "staticlib" | "cdylib"
                        )
                    })
                })
                .map(|target| target.name.replace('-', "_"))
            else {
                continue;
            };
            if !renamed && dependency.name != alias {
                continue;
            }
            rows.insert(Resolution {
                declaration: index,
                producer: packages.ids[&dependency.pkg.repr].clone(),
                alias: dependency.name.clone(),
            });
        }
    }
    Ok(rows.into_iter().collect())
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn cargo_config() -> Result<serde_json::Value> {
    let output = plan::run(
        cargo().args(["-Z", "unstable-options", "config", "get", "--format=json"]),
        "effective Cargo config",
    )?;
    serde_json::from_slice(&output).into_app_err("cannot decode effective Cargo config")
}

fn validate_ordinary_config() -> Result<()> {
    crate::evidence::ensure_no_configured_workspace_wrapper()?;
    let config = cargo_config()?;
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

pub(super) fn run_native(
    manifest: &Path,
    flags: &[OsString],
    workspace: &Workspace,
    selected_paths: &BTreeSet<PathBuf>,
    checks: &[Check],
) -> Result<bool> {
    validate_ordinary_config()?;
    let cargo = metadata(manifest)?;
    let packages = Packages::new(&cargo)?;
    let selected = cargo
        .workspace_packages()
        .into_iter()
        .filter(|package| selected_paths.contains(package.manifest_path.as_std_path()))
        .map(|package| packages.ids[&package.id.repr].clone())
        .collect::<BTreeSet<_>>();
    if selected.is_empty() || selected.len() != selected_paths.len() {
        ohno::bail!("compiler evidence needs a nonempty, unchanged package selection");
    }
    let declarations = inventory(workspace, &packages, selected_paths)?;
    let resolve = resolutions(&packages, &declarations)?;
    let app = Applicability {
        declarations: &declarations,
        resolve: &resolve,
        platforms: None,
    };
    let mut phases = Vec::new();
    let recipe = plan::Recipe {
        manifest,
        selectors: flags,
    };
    for (phase, directory) in [(Phase::Plain, "plain"), (Phase::AllTargets, "all-targets")] {
        let target = workspace.evidence_target_dir.path().join(directory);
        phases.push(plan::check(&recipe, &target, &packages, &selected, &app, phase)?);
    }
    let pending = crate::verdict::native_doctest_candidates(&app, &phases, checks);
    let doc_candidates = pending.iter().map(|index| declarations[*index].owner.clone()).collect();
    let (docs, active) = crate::doctests::collect(&recipe, workspace, &packages, &doc_candidates, &app, &pending)?;
    let failed = crate::verdict::judge_ordinary(&app, &phases, &docs, active, checks)?;
    if !failed {
        println!(
            "No selected dependency problems found in {} package(s) for Cargo's configured scope.",
            selected.len()
        );
    }
    Ok(failed)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn probe_cfg_requires_rustc_output() {
        assert!(parse_probe_cfg(&[]).unwrap_err().to_string().contains("returned no cfg"));
        let cfg = ["debug_assertions".into(), "target_os=\"windows\"".into()];
        assert_eq!(parse_probe_cfg(&cfg).unwrap().len(), 2);
    }
}
