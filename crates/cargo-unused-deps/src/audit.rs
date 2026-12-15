// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Collection and validation of bounded native evidence.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand};
use cargo_platform::Cfg;
use ohno::IntoAppError;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::detect::{self, Catalog, Section};
use crate::edges::{Applicability, Declaration, Exclusion, Kind, Phase, Resolution};
use crate::plan::{self, CheckEvidence, Packages};
use crate::{Check, PackageSelection, Result, Workspace};

const RECIPE: &str = "native-all-features-dev-profile-v2";
const MAX_LEG_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Inputs {
    repository: String,
    commit: String,
    dirty: bool,
    tree: String,
    lock: String,
    source: String,
    #[serde(deserialize_with = "crate::edges::canonical_set")]
    selected: BTreeSet<String>,
    #[serde(deserialize_with = "crate::edges::canonical_set")]
    checks: BTreeSet<String>,
    excluded: Vec<String>,
    require_workspace: bool,
    checker_version: String,
    checker_source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    release: String,
    commit: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Native {
    triple: String,
    cfg: Vec<String>,
    flags: Vec<String>,
    cargo: Tool,
    rustc: Tool,
    rustdoc: Tool,
    checker_binary: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CatalogRows {
    workspace: bool,
    unused: Vec<String>,
    stale: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Availability {
    Assessed,
    NoConsumer,
    InactivePlatform,
    InactiveOptional,
    Excluded,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Leg {
    schema: u8,
    recipe: String,
    inputs: Inputs,
    native: Native,
    run: String,
    job: String,
    catalog: CatalogRows,
    declarations: Vec<Declaration>,
    resolve: Vec<Resolution>,
    checks: Vec<CheckEvidence>,
    doctests: Vec<crate::doctests::Coverage>,
    availability: Vec<Availability>,
}

fn metadata(manifest: &Path, locked: bool) -> Result<Metadata> {
    let mut command = MetadataCommand::new();
    command
        .manifest_path(dunce::simplified(manifest))
        .features(cargo_metadata::CargoOpt::AllFeatures);
    if locked {
        command.other_options(vec!["--locked".into()]);
    }
    command.exec().into_app_err("cannot resolve workspace dependency metadata")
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

fn catalog(manifest: &Path) -> Result<CatalogRows> {
    let document = detect::read_manifest(manifest)?;
    let Catalog::Workspace(catalog) = detect::catalog(&document)? else {
        return Ok(CatalogRows {
            workspace: false,
            unused: vec![],
            stale: vec![],
        });
    };
    let inheritance = detect::inherited(&crate::members_of(manifest)?)?;
    let root = manifest
        .parent()
        .ok_or_else(|| ohno::app_err!("workspace manifest has no parent"))?;
    let (unused, stale) = detect::partition(&catalog, &inheritance, root, None::<fn() -> Result<()>>, Path::canonicalize)?;
    Ok(CatalogRows {
        workspace: true,
        unused,
        stale,
    })
}

fn sha(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| [DIGITS[usize::from(byte >> 4)] as char, DIGITS[usize::from(byte & 15)] as char])
        .collect()
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    plan::run(Command::new("git").current_dir(root).args(args), "Git input inventory")
}

fn text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).into_app_err("tool output was not Unicode")
}

pub(super) fn lexical_absolute(path: &Path) -> Result<PathBuf> {
    let path = dunce::simplified(path);
    if !path.is_absolute() {
        ohno::bail!("source path is not absolute: {}", path.display());
    }
    let mut absolute = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if absolute.pop() => {}
            std::path::Component::ParentDir => ohno::bail!("source path escapes its volume: {}", path.display()),
            part => absolute.push(part),
        }
    }
    Ok(absolute)
}

struct Checkout {
    repository: String,
    commit: String,
    tree: String,
    dirty: bool,
    source: String,
    inventory: SourceInventory,
}

pub(super) struct SourceInventory {
    root: PathBuf,
    files: BTreeSet<String>,
}

impl SourceInventory {
    pub(super) fn audit(
        &self,
        evidence: Option<&crate::attest::DepInfo>,
        cwd: &Path,
        primary: Option<&Path>,
        package: &cargo_metadata::Package,
    ) -> Result<()> {
        let evidence = evidence.ok_or_else(|| ohno::app_err!("missing rustc dep-info evidence"))?;
        let external_package = package
            .source
            .as_ref()
            .and_then(|_| package.manifest_path.parent())
            .map(cargo_metadata::camino::Utf8Path::as_std_path);
        if evidence.verify_environment(package)? {
            self.audit_path(package.manifest_path.as_std_path(), external_package)?;
        }
        for path in evidence.prerequisites(cwd, primary)? {
            self.audit_path(&path, external_package)?;
        }
        Ok(())
    }

    fn audit_path(&self, path: &Path, external_package: Option<&Path>) -> Result<()> {
        let lexical = lexical_absolute(path)?;
        let canonical = dunce::canonicalize(path).into_app_err(format!("cannot resolve rustc source {}", path.display()))?;
        if lexical != canonical {
            ohno::bail!("rustc source uses a symlink or cannot be represented exactly: {}", path.display());
        }
        let included = match plan::portable_path(&self.root, &lexical) {
            Ok(relative) => self.files.contains(&relative),
            Err(_) => external_package.is_some_and(|root| lexical.starts_with(root)),
        };
        if !included {
            ohno::bail!(
                "rustc source {} is not in the Git input inventory; include it in Git's inventory or use ordinary checking",
                path.display()
            );
        }
        Ok(())
    }
}

fn checkout(root: &Path) -> Result<Checkout> {
    let top = git(root, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(text(&top)?.trim());
    let origin = git(top, &["remote", "get-url", "origin"])?;
    let origin = text(&origin)?.trim();
    if !origin.starts_with("https://") || origin.contains('@') || origin.contains('?') || origin.contains('#') {
        ohno::bail!("matrix mode requires a portable HTTPS Git origin without user information");
    }
    let commit = git(top, &["rev-parse", "HEAD"])?;
    let commit = text(&commit)?.trim().to_owned();
    let listing = git(top, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
    let dirty = !git(top, &["status", "--porcelain", "--untracked-files=normal"])?.is_empty();
    let top = dunce::canonicalize(top).into_app_err("cannot resolve Git root")?;
    let root = dunce::canonicalize(root).into_app_err("cannot resolve workspace root")?;
    let relative_root = plan::portable_path(&top, &root)?;
    let files: BTreeSet<_> = text(&listing)?.split('\0').filter(|path| !path.is_empty()).collect();
    let workspace_manifest = if relative_root.is_empty() {
        "Cargo.toml".into()
    } else {
        format!("{relative_root}/Cargo.toml")
    };
    if !files.contains(workspace_manifest.as_str()) {
        ohno::bail!("matrix mode needs a Git-inventoried workspace manifest (not an ignored workspace)");
    }
    let mut digest = Sha256::new();
    for path in &files {
        let file = top.join(path);
        digest.update((path.len() as u64).to_le_bytes());
        digest.update(path.as_bytes());
        match fs::symlink_metadata(&file) {
            Ok(info) if info.is_file() => {
                digest.update(b"file");
                digest.update(Sha256::digest(fs::read(&file).into_app_err("cannot fingerprint input file")?));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => digest.update(b"missing"),
            _ => ohno::bail!("matrix input is not a regular file: {path}"),
        }
    }
    Ok(Checkout {
        repository: origin.to_owned(),
        commit,
        tree: hex(&digest.finalize()),
        dirty,
        source: relative_root,
        inventory: SourceInventory {
            root: top,
            files: files.into_iter().map(str::to_owned).collect(),
        },
    })
}

fn checkout_inputs(
    manifest: &Path,
    selected: BTreeSet<String>,
    selection: &PackageSelection,
    checks: &[Check],
    require_workspace: bool,
) -> Result<(Inputs, SourceInventory)> {
    let root = manifest
        .parent()
        .ok_or_else(|| ohno::app_err!("workspace manifest has no parent"))?;
    let Checkout {
        repository,
        commit,
        tree,
        dirty,
        source,
        inventory,
    } = checkout(root)?;
    let lock = sha(&fs::read(root.join("Cargo.lock")).into_app_err("matrix mode requires a readable Cargo.lock")?);
    let mut excluded = selection.exclude.clone();
    excluded.sort();
    excluded.dedup();
    let checker_source = [
        include_str!("attest.rs"),
        include_str!("audit.rs"),
        include_str!("detect.rs"),
        include_str!("doctests.rs"),
        include_str!("edges.rs"),
        include_str!("evidence.rs"),
        include_str!("fix.rs"),
        include_str!("lib.rs"),
        include_str!("main.rs"),
        include_str!("plan.rs"),
        include_str!("verdict.rs"),
        include_str!("../Cargo.toml"),
    ]
    .into_iter()
    .map(|source| sha(source.replace("\r\n", "\n").as_bytes()))
    .collect::<Vec<_>>()
    .join("\n");
    let checks = [("unused", Check::Unused), ("misplaced", Check::Misplaced)]
        .into_iter()
        .filter(|(_, check)| check.wanted(checks))
        .map(|(name, _)| name.to_owned())
        .collect();
    Ok((
        Inputs {
            repository,
            commit,
            dirty,
            tree,
            lock,
            source,
            selected,
            checks,
            excluded,
            require_workspace,
            checker_version: env!("CARGO_PKG_VERSION").to_owned(),
            checker_source: sha(checker_source.as_bytes()),
        },
        inventory,
    ))
}

fn read_tool_version(bytes: &[u8]) -> Result<(Tool, String)> {
    let raw = text(bytes)?;
    let field = |key| {
        raw.lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::to_owned)
            .ok_or_else(|| ohno::app_err!("compiler version output does not report {key}"))
    };
    let commit = field("commit-hash: ").or_else(|error| {
        raw.lines()
            .next()
            .and_then(|line| line.split_once("-ms-"))
            .and_then(|(_, suffix)| suffix.strip_suffix(')'))
            .and_then(|suffix| suffix.split_once('+'))
            .filter(|(_, digest)| digest.len() >= 9 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .map(|(build, digest)| format!("ms-{build}+{digest}"))
            .ok_or(error)
    })?;
    Ok((
        Tool {
            release: field("release: ")?,
            commit,
        },
        field("host: ")?,
    ))
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn rustc() -> Command {
    Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
}

fn native() -> Result<Native> {
    let (cargo, cargo_host) = read_tool_version(&plan::run(cargo().args(["--version", "--verbose"]), "selected Cargo identity")?)?;
    let (rustc, triple) = read_tool_version(&plan::run(rustc().arg("-vV"), "selected rustc identity")?)?;
    if triple != cargo_host {
        ohno::bail!("Cargo host {cargo_host} differs from rustc host {triple}");
    }
    let flags = effective_config(&triple)?;
    let (rustdoc, doc_host) = read_tool_version(&plan::run(
        Command::new(crate::doctests::selected_rustdoc()?).arg("-vV"),
        "selected rustdoc identity",
    )?)?;
    if doc_host != triple || rustdoc != rustc || !rustc.release.contains("nightly") {
        ohno::bail!("matrix mode requires matching nightly rustc and rustdoc on the native host");
    }
    let cfg = compiler_cfg(&triple, &flags)?;
    let executable = std::env::current_exe().into_app_err("cannot locate checker executable")?;
    let checker_binary = sha(&fs::read(executable).into_app_err("cannot fingerprint checker executable")?);
    Ok(Native {
        triple,
        cfg,
        flags,
        cargo,
        rustc,
        rustdoc,
        checker_binary,
    })
}

fn compiler_cfg(triple: &str, flags: &[String]) -> Result<Vec<String>> {
    if triple.is_empty()
        || !triple
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        ohno::bail!("unsupported native compiler triple");
    }
    let cfg = plan::run(
        self::rustc().args(flags).args(["--target", triple, "--print", "cfg"]),
        "native compiler cfg",
    )?;
    let mut cfg = text(&cfg)?.lines().map(str::to_owned).collect::<Vec<_>>();
    cfg.sort();
    Ok(cfg)
}

fn cargo_config() -> Result<serde_json::Value> {
    let output = plan::run(
        cargo().args(["-Z", "unstable-options", "config", "get", "--format=json"]),
        "effective Cargo config",
    )?;
    serde_json::from_slice(&output).into_app_err("cannot decode effective Cargo config")
}

fn cargo_config_bool(file: &serde_json::Value, env: &str) -> Option<bool> {
    match std::env::var_os(env) {
        Some(value) => value.to_str()?.parse().ok(),
        None => file.as_bool(),
    }
}

fn split_flags(flags: &str) -> Vec<String> {
    flags.split_ascii_whitespace().map(str::to_owned).collect()
}

fn configured_flags(value: &serde_json::Value) -> Result<Vec<String>> {
    match value {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::String(flags) => Ok(split_flags(flags)),
        _ => serde_json::from_value(value.clone()).into_app_err("invalid Cargo flags configuration"),
    }
}

fn effective_config(native: &str) -> Result<Vec<String>> {
    for key in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_TARGET",
    ] {
        if std::env::var_os(key).is_some_and(|value| !value.is_empty()) {
            ohno::bail!("cannot attest the native recipe with {key} set");
        }
    }
    let config = cargo_config()?;
    for field in ["target", "rustc", "rustc-wrapper", "rustc-workspace-wrapper", "rustdoc"] {
        if config["build"].get(field).is_some() {
            ohno::bail!("cannot attest Cargo build.{field} for the native recipe");
        }
    }
    if config["target"].as_object().is_some_and(|targets| {
        targets
            .iter()
            .any(|(target, table)| target.starts_with("cfg(") && (table.get("rustflags").is_some() || table.get("rustdocflags").is_some()))
    }) || config["env"].as_object().is_some_and(|env| !env.is_empty())
        || config.get("include").is_some()
    {
        ohno::bail!("cannot attest target flags, Cargo environment, or included configuration in the native recipe");
    }
    let target = &config["target"][native];
    if target.as_object().is_some_and(|table| {
        table.iter().any(|(key, value)| {
            // Cargo reserves these keys in the same namespace as build-script overrides.
            value.is_object() && !matches!(key.as_str(), "ar" | "linker" | "runner" | "rustflags" | "rustdocflags")
        })
    }) {
        ohno::bail!("cannot attest Cargo target build-script overrides for the native recipe");
    }
    let target_env = format!("CARGO_TARGET_{}", native.replace('-', "_").to_ascii_uppercase());
    let target_flags = &target["rustflags"];
    let build_flags = &config["build"]["rustflags"];
    let flags: Vec<String> = if let Ok(flags) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        flags.split('\u{1f}').filter(|flag| !flag.is_empty()).map(str::to_owned).collect()
    } else if let Ok(flags) = std::env::var("RUSTFLAGS") {
        split_flags(&flags)
    } else if let Ok(flags) = std::env::var(format!("{target_env}_RUSTFLAGS")) {
        if !target_flags.is_null() {
            ohno::bail!("cannot attest combined Cargo target rustflags from files and environment for the native recipe");
        }
        split_flags(&flags)
    } else if !target_flags.is_null() {
        configured_flags(target_flags)?
    } else if let Ok(flags) = std::env::var("CARGO_BUILD_RUSTFLAGS") {
        if !build_flags.is_null() {
            ohno::bail!("cannot attest combined Cargo build rustflags from files and environment for the native recipe");
        }
        split_flags(&flags)
    } else {
        configured_flags(build_flags)?
    };
    validate_flags(&flags)?;
    validate_host_flags(&config, native, &flags)?;
    for key in [
        "RUSTDOC",
        "CARGO_BUILD_RUSTDOC",
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTDOCFLAGS",
        &format!("{target_env}_RUSTDOCFLAGS"),
    ] {
        if std::env::var_os(key).is_some_and(|value| !value.is_empty()) {
            ohno::bail!("cannot attest the native rustdoc recipe with {key} set");
        }
    }
    if !config["build"]["rustdocflags"].is_null() || !target["rustdocflags"].is_null() {
        ohno::bail!("cannot attest overridden rustdoc flags");
    }
    Ok(flags)
}

fn validate_host_flags(config: &serde_json::Value, native: &str, flags: &[String]) -> Result<()> {
    let host = &config["host"];
    let host_env = format!("CARGO_HOST_{}_RUSTFLAGS", native.replace('-', "_").to_ascii_uppercase());
    let native_host_table = host[native].is_object();
    let mut selected_host_flags_declared = false;
    // A matching triple table replaces the whole generic table, even when it has no flags.
    // Cargo consults the triple-specific environment setting only if that host table exists.
    for (table, env, selected) in [
        (host, Some("CARGO_HOST_RUSTFLAGS"), !native_host_table),
        (&host[native], native_host_table.then_some(host_env.as_str()), native_host_table),
    ] {
        let file = table.get("rustflags");
        let env = env.and_then(std::env::var_os);
        selected_host_flags_declared |= selected && (file.is_some() || env.is_some());
        let attested = |candidate: Vec<String>| candidate == flags && validate_flags(&candidate).is_ok();
        // Cargo appends same-level environment flags to file flags, even for string-valued files.
        if (file.is_some() && env.is_some() && !flags.is_empty())
            || file.is_some_and(|value| !configured_flags(value).is_ok_and(attested))
            || env.is_some_and(|value| !value.to_str().is_some_and(|value| attested(split_flags(value))))
        {
            ohno::bail!("cannot attest Cargo host rustflags for the portable native recipe");
        }
    }
    let unstable = &config["unstable"];
    let host_config = cargo_config_bool(&unstable["host-config"], "CARGO_UNSTABLE_HOST_CONFIG").unwrap_or_default();
    let target_applies_gate = cargo_config_bool(&unstable["target-applies-to-host"], "CARGO_UNSTABLE_TARGET_APPLIES_TO_HOST");
    // On the native invocation Cargo uses target flags unless the gate is active and
    // target-applies-to-host resolves to false. With host-config disabled, host-only flags are empty.
    let target_applies = cargo_config_bool(&config["target-applies-to-host"], "CARGO_TARGET_APPLIES_TO_HOST").unwrap_or(!host_config);
    if target_applies_gate == Some(true) && !target_applies && !flags.is_empty() && (!host_config || !selected_host_flags_declared) {
        ohno::bail!("cannot attest Cargo host rustflags for the portable native recipe");
    }
    Ok(())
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

fn validate_flags(flags: &[String]) -> Result<()> {
    let mut flags = flags.iter().map(String::as_str);
    while let Some(flag) = flags.next() {
        let value = if flag == "-C" { flags.next() } else { flag.strip_prefix("-C") };
        if !value.and_then(|value| value.strip_prefix("target-cpu=")).is_some_and(|cpu| {
            !cpu.is_empty() && cpu != "native" && cpu.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        }) {
            ohno::bail!("unsupported rule-changing rustflags in the portable native recipe");
        }
    }
    Ok(())
}

pub(super) fn parse_cfg(lines: &[String]) -> Result<Vec<Cfg>> {
    if !lines.windows(2).all(|pair| pair[0] < pair[1]) || lines.is_empty() {
        ohno::bail!("missing or noncanonical native cfg");
    }
    parse_probe_cfg(lines)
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

struct Prepared {
    inputs: Inputs,
    sources: SourceInventory,
    declarations: Vec<Declaration>,
    resolve: Vec<Resolution>,
    catalog: CatalogRows,
}

fn capture_leg(context: &Context<'_>, recipe: &plan::Recipe<'_>, packages: &Packages<'_>, prepared: Prepared, job: String) -> Result<Leg> {
    let Prepared {
        inputs,
        sources,
        declarations,
        resolve,
        catalog,
    } = prepared;
    let native = native()?;
    let recipe = recipe.for_strict_target(&native.triple)?;
    let cfg = parse_cfg(&native.cfg)?;
    let app = Applicability {
        declarations: &declarations,
        resolve: &resolve,
        native: &native.triple,
        cfg: &cfg,
        platforms: None,
    };
    let mut checks = Vec::new();
    for (phase, directory) in [(Phase::Plain, "plain"), (Phase::AllTargets, "all-targets")] {
        let target = context.workspace.evidence_target_dir.path().join(directory);
        checks.push(plan::check(&recipe, &target, packages, &inputs.selected, &app, phase, Some(&sources))?.0);
    }
    let (doctests, _) = crate::doctests::collect(&recipe, context.workspace, packages, &inputs.selected, &app, None, Some(&sources))?;
    let availability = availability(&app, &checks, &doctests)?;
    Ok(Leg {
        schema: 1,
        recipe: RECIPE.into(),
        inputs,
        native,
        run: context.run.into(),
        job,
        catalog,
        declarations,
        resolve,
        checks,
        doctests,
        availability,
    })
}

fn availability(app: &Applicability<'_>, checks: &[CheckEvidence], doctests: &[crate::doctests::Coverage]) -> Result<Vec<Availability>> {
    let assessed: BTreeSet<_> = checks
        .iter()
        .flat_map(|phase| &phase.observed)
        .chain(doctests.iter().flat_map(|docs| &docs.observed))
        .flat_map(|job| &job.slots)
        .flat_map(|slot| &slot.members)
        .copied()
        .collect();
    app.declarations
        .iter()
        .enumerate()
        .map(|(index, declaration)| {
            Ok(if declaration.exclusion.is_some() {
                Availability::Excluded
            } else if !app.active(declaration)? {
                Availability::InactivePlatform
            } else if assessed.contains(&index) {
                Availability::Assessed
            } else if declaration.optional {
                Availability::InactiveOptional
            } else {
                Availability::NoConsumer
            })
        })
        .collect()
}

fn validate_leg(
    leg: &Leg,
    inputs: &Inputs,
    declarations: &[Declaration],
    resolve: &[Resolution],
    catalog: &CatalogRows,
    run: &str,
    doctest_targets: &BTreeSet<crate::edges::Target>,
) -> Result<()> {
    if leg.schema != 1
        || leg.recipe != RECIPE
        || leg.run != run
        || leg.job.is_empty()
        || leg.inputs != *inputs
        || leg.declarations != declarations
        || leg.resolve != resolve
        || leg.catalog != *catalog
    {
        ohno::bail!(
            "incompatible dependency audit evidence for {} (schema, recipe, run, checkout, or inventory)",
            leg.native.triple
        );
    }
    if leg.checks.iter().map(|check| check.phase).ne([Phase::Plain, Phase::AllTargets]) {
        ohno::bail!("missing or unexpected compiler phase for {}", leg.native.triple);
    }
    let cfg = parse_cfg(&leg.native.cfg)?;
    validate_flags(&leg.native.flags)?;
    if leg.native.rustdoc != leg.native.rustc
        || !leg.native.rustc.release.contains("nightly")
        || leg.native.checker_binary.len() != 64
        || !leg.native.checker_binary.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        ohno::bail!("incompatible toolchain or binary identity for {}", leg.native.triple);
    }
    let app = Applicability {
        declarations,
        resolve,
        native: &leg.native.triple,
        cfg: &cfg,
        platforms: None,
    };
    for check in &leg.checks {
        check.validate(&app)?;
        if check
            .observed
            .iter()
            .any(|job| !inputs.selected.contains(&job.job.consumer.target.package))
        {
            ohno::bail!("unexpected compiler package in {}", leg.native.triple);
        }
    }
    let plain_packages: BTreeSet<_> = leg.checks[0]
        .observed
        .iter()
        .filter(|job| job.role().is_ok_and(|role| role == crate::edges::Role::Ordinary))
        .map(|job| &job.job.consumer.target.package)
        .collect();
    if !plain_packages.into_iter().eq(inputs.selected.iter()) {
        ohno::bail!("plain phase did not cover the requested packages for {}", leg.native.triple);
    }
    for coverage in &leg.doctests {
        coverage.validate(&app)?;
    }
    let mut actual_targets = BTreeSet::new();
    if leg
        .doctests
        .iter()
        .any(|coverage| !actual_targets.insert(coverage.job.consumer.target.clone()))
        || actual_targets != *doctest_targets
    {
        ohno::bail!("doctest coverage differs from selected Cargo targets for {}", leg.native.triple);
    }
    if leg.availability != availability(&app, &leg.checks, &leg.doctests)? {
        ohno::bail!("declaration applicability is inconsistent in {}", leg.native.triple);
    }
    Ok(())
}

fn write_leg(path: &Path, leg: &Leg) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut pending = tempfile::NamedTempFile::new_in(parent).into_app_err("cannot create pending evidence file")?;
    serde_json::to_writer(&mut pending, leg).into_app_err("cannot serialize native evidence")?;
    pending.write_all(b"\n").into_app_err("cannot finish native evidence")?;
    publish_leg(pending, path)
}

fn publish_leg(pending: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    let len = pending.as_file().metadata().into_app_err("cannot measure native evidence")?.len();
    if len > MAX_LEG_BYTES {
        ohno::bail!("native evidence exceeds size limit: {len} bytes (maximum {MAX_LEG_BYTES})");
    }
    pending.as_file().sync_all().into_app_err("cannot flush native evidence")?;
    pending
        .persist_noclobber(path)
        .into_app_err("cannot publish native evidence to an existing or unwritable path")?;
    Ok(())
}

fn read_leg(path: &Path, digest: &str) -> Result<Leg> {
    let file = fs::File::open(path).into_app_err(format!("cannot open evidence {}", path.display()))?;
    let mut bytes = Vec::new();
    BufReader::new(file)
        .take(MAX_LEG_BYTES + 1)
        .read_to_end(&mut bytes)
        .into_app_err("failed to read native evidence")?;
    if bytes.len() as u64 > MAX_LEG_BYTES || sha(&bytes) != digest {
        ohno::bail!(
            "native evidence exceeds size limit or publisher checksum differs: {}",
            path.display()
        );
    }
    serde_json::from_slice(&bytes).into_app_err(format!("invalid v1 evidence file {}", path.display()))
}

pub(super) enum Mode {
    Collect(PathBuf, String),
    Reconcile(Vec<PathBuf>, Vec<String>, Vec<String>, Vec<String>),
}

pub(super) struct Context<'a> {
    pub workspace: &'a Workspace,
    pub selected_paths: &'a BTreeSet<PathBuf>,
    pub selection: &'a PackageSelection,
    pub checks: &'a [Check],
    pub require_workspace: bool,
    pub run: &'a str,
}

pub(super) fn run(recipe: &plan::Recipe<'_>, context: &Context<'_>, mode: Mode) -> Result<bool> {
    if context.run.is_empty() || context.selected_paths.is_empty() {
        ohno::bail!("matrix mode needs a run identity and a nonempty workspace selection");
    }
    let cargo = metadata(recipe.manifest, true)?;
    let packages = Packages::new(&cargo, true)?;
    let selected = cargo
        .workspace_packages()
        .into_iter()
        .filter(|package| context.selected_paths.contains(package.manifest_path.as_std_path()))
        .map(|package| packages.ids[&package.id.repr].clone())
        .collect::<BTreeSet<_>>();
    if selected.len() != context.selected_paths.len() {
        ohno::bail!("workspace selection changed during locked resolution");
    }

    let declarations = inventory(context.workspace, &packages, context.selected_paths)?;
    let (inputs, sources) = checkout_inputs(
        recipe.manifest,
        selected,
        context.selection,
        context.checks,
        context.require_workspace,
    )?;
    for package in cargo.packages.iter().filter(|package| package.source.is_none()) {
        sources.audit_path(package.manifest_path.as_std_path(), None)?;
    }
    let prepared = Prepared {
        inputs,
        sources,
        resolve: resolutions(&packages, &declarations)?,
        declarations,
        catalog: catalog(recipe.manifest)?,
    };
    run_matrix(recipe, context, mode, &packages, prepared)
}

pub(super) fn run_native(
    manifest: &Path,
    flags: &[OsString],
    workspace: &Workspace,
    selected_paths: &BTreeSet<PathBuf>,
    checks: &[Check],
) -> Result<bool> {
    validate_ordinary_config()?;
    let cargo = metadata(manifest, false)?;
    let packages = Packages::new(&cargo, false)?;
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
        native: "",
        cfg: &[],
        platforms: None,
    };
    let mut phases = Vec::new();
    let recipe = plan::Recipe {
        manifest,
        selectors: flags,
        locked: false,
        split_debuginfo: None,
    };
    for (phase, directory) in [(Phase::Plain, "plain"), (Phase::AllTargets, "all-targets")] {
        let target = workspace.evidence_target_dir.path().join(directory);
        let (evidence, platforms) = plan::check(&recipe, &target, &packages, &selected, &app, phase, None)?;
        let platforms = platforms.ok_or_else(|| ohno::app_err!("ordinary check is missing its Cargo compiler platforms"))?;
        phases.push((evidence, platforms));
    }
    let pending = crate::verdict::native_doctest_candidates(&app, &phases, checks);
    let doc_candidates = pending.iter().map(|index| declarations[*index].owner.clone()).collect();
    let (docs, active) = crate::doctests::collect(&recipe, workspace, &packages, &doc_candidates, &app, Some(&pending), None)?;
    let failed = crate::verdict::judge_ordinary(&app, &phases, &docs, active, checks)?;
    if !failed {
        println!(
            "No selected dependency problems found in {} package(s) for Cargo's configured scope.",
            selected.len()
        );
    }
    Ok(failed)
}

fn run_matrix(recipe: &plan::Recipe<'_>, context: &Context<'_>, mode: Mode, packages: &Packages<'_>, prepared: Prepared) -> Result<bool> {
    let doctest_targets = packages.doctest_targets(&prepared.inputs.selected)?;
    match mode {
        Mode::Collect(path, job) => {
            if job.is_empty() {
                ohno::bail!("collection requires a publisher job identity");
            }
            let leg = capture_leg(context, recipe, packages, prepared, job)?;
            let (current, _) = checkout_inputs(
                recipe.manifest,
                leg.inputs.selected.clone(),
                context.selection,
                context.checks,
                context.require_workspace,
            )?;
            validate_leg(
                &leg,
                &current,
                &leg.declarations,
                &leg.resolve,
                &leg.catalog,
                context.run,
                &doctest_targets,
            )?;
            write_leg(&path, &leg)?;
            println!("Collected native evidence for {} (not a verdict).", leg.native.triple);
            Ok(false)
        }
        Mode::Reconcile(paths, triples, jobs, digests) => {
            let Prepared {
                inputs,
                declarations,
                resolve,
                catalog,
                ..
            } = prepared;
            if paths.len() != triples.len()
                || triples.len() != jobs.len()
                || jobs.len() != digests.len()
                || triples.iter().collect::<BTreeSet<_>>().len() != triples.len()
                || jobs.iter().collect::<BTreeSet<_>>().len() != jobs.len()
            {
                ohno::bail!("provide one evidence file, trusted native triple, publisher job and checksum per required leg");
            }
            let verifier = native()?;
            let mut legs: Vec<Leg> = Vec::new();
            for (((path, triple), job), digest) in paths.iter().zip(&triples).zip(&jobs).zip(&digests) {
                let leg = read_leg(path, digest)?;
                if leg.native.triple != *triple || leg.job != *job {
                    ohno::bail!("wrong native triple or publisher for {}", path.display());
                }
                validate_leg(&leg, &inputs, &declarations, &resolve, &catalog, context.run, &doctest_targets)?;
                if verifier.rustc != leg.native.rustc || verifier.rustdoc != leg.native.rustdoc || verifier.cargo != leg.native.cargo {
                    ohno::bail!("published toolchain for {triple} differs from the reconciliation toolchain");
                }
                let expected_flags = effective_config(triple)?;
                if leg.native.flags != expected_flags || leg.native.cfg != compiler_cfg(triple, &expected_flags)? {
                    ohno::bail!("published compiler flags or cfg differ from the trusted recipe for {triple}");
                }
                verify_plan(recipe, packages, &inputs, &verifier, &leg)?;
                legs.push(leg);
            }
            let mut failed = !catalog.unused.is_empty() || !catalog.workspace && context.require_workspace;
            if !catalog.unused.is_empty() {
                crate::report_unused(recipe.manifest, &catalog.unused);
            }
            crate::report_stale(&catalog.stale);
            failed |= crate::verdict::judge_matrix(
                &declarations,
                legs.iter().map(|leg| {
                    (
                        leg.native.triple.as_str(),
                        leg.native.cfg.as_slice(),
                        leg.checks
                            .iter()
                            .flat_map(|check| &check.observed)
                            .chain(leg.doctests.iter().flat_map(|docs| &docs.observed)),
                    )
                }),
                context.checks,
            )?;
            if !failed {
                println!("No selected dependency problems in the native matrix: {}.", triples.join(", "));
            }
            Ok(failed)
        }
    }
}

fn verify_plan(recipe: &plan::Recipe<'_>, packages: &Packages<'_>, inputs: &Inputs, verifier: &Native, leg: &Leg) -> Result<()> {
    let host = Applicability {
        declarations: &[],
        resolve: &[],
        native: &verifier.triple,
        cfg: &parse_cfg(&verifier.cfg)?,
        platforms: None,
    };
    let published = Applicability {
        declarations: &leg.declarations,
        resolve: &leg.resolve,
        native: &leg.native.triple,
        cfg: &parse_cfg(&leg.native.cfg)?,
        platforms: None,
    };
    let recipe = recipe.for_strict_target(published.native)?;
    for check in &leg.checks {
        recipe.verify(check, packages, &inputs.selected, &host, &published)?;
    }
    for docs in &leg.doctests {
        recipe.verify_doctest(&docs.job, packages, &host, &published)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_version_evidence_requires_a_hash_release_and_host() {
        let fields = "\nrelease: 1.99.0-nightly\nhost: x86_64-pc-windows-msvc\n";
        for (version, hash) in [
            ("rustc 1.99.0-nightly (fixture)\ncommit-hash: abcdef0123", "abcdef0123"),
            ("rustc 1.99.0-nightly (fixture-ms-1.0+abcdef0123)", "ms-1.0+abcdef0123"),
        ] {
            let (tool, host) = read_tool_version(format!("{version}{fields}").as_bytes()).unwrap();
            assert_eq!(tool.commit, hash);
            assert_eq!(tool.release, "1.99.0-nightly");
            assert_eq!(host, "x86_64-pc-windows-msvc");
        }
        for (version, missing) in [
            ("rustc nightly (fixture-ms-1.0+bad)\nrelease: nightly\nhost: fixture", "commit-hash"),
            ("rustc nightly\ncommit-hash: 123456789\nhost: fixture", "release"),
            ("rustc nightly\ncommit-hash: 123456789\nrelease: nightly", "host"),
        ] {
            assert!(read_tool_version(version.as_bytes()).unwrap_err().to_string().contains(missing));
        }
        assert!(read_tool_version(b"\xff").unwrap_err().to_string().contains("not Unicode"));
    }

    #[test]
    fn portable_native_policy_refuses_noncanonical_cfg_and_rule_changing_flags() {
        for cfg in [
            vec![],
            vec!["unix".into(), "unix".into()],
            vec!["unix".into(), "debug_assertions".into()],
        ] {
            assert!(parse_cfg(&cfg).unwrap_err().to_string().contains("noncanonical native cfg"));
        }
        assert!(parse_probe_cfg(&[]).unwrap_err().to_string().contains("returned no cfg"));
        let cfg = ["debug_assertions".into(), "target_os=\"windows\"".into()];
        assert_eq!(parse_cfg(&cfg).unwrap().len(), 2);
        for flags in [
            vec!["-C".into()],
            vec!["-Ctarget-cpu=native".into()],
            vec!["-Ctarget-cpu=".into()],
            vec!["-Ctarget-cpu=local,cpu".into()],
            vec!["--cfg".into(), "unix".into()],
        ] {
            assert!(validate_flags(&flags).unwrap_err().to_string().contains("rule-changing rustflags"));
        }
        validate_flags(&["-C".into(), "target-cpu=x86-64-v3".into()]).unwrap();
        assert!(
            compiler_cfg("../target.json", &[])
                .unwrap_err()
                .to_string()
                .contains("unsupported native compiler triple")
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "publishes a real file and checks its destination length")]
    fn publishes_leg_at_size_limit() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("evidence.json");
        let pending = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        pending.as_file().set_len(MAX_LEG_BYTES).unwrap();

        publish_leg(pending, &path).unwrap();

        assert_eq!(fs::metadata(path).unwrap().len(), MAX_LEG_BYTES);
    }

    #[test]
    #[cfg_attr(miri, ignore = "checks that oversized file publication leaves no destination")]
    fn rejects_leg_above_size_limit_without_publishing() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("evidence.json");
        let pending = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        pending.as_file().set_len(MAX_LEG_BYTES + 1).unwrap();

        let error = publish_leg(pending, &path).unwrap_err();

        assert!(error.to_string().contains("exceeds size limit"), "{error}");
        assert!(!path.try_exists().unwrap());
    }

    #[test]
    #[cfg_attr(miri, ignore = "checks that filesystem publication preserves existing destination bytes")]
    fn preserves_existing_leg_on_publication_conflict() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("evidence.json");
        fs::write(&path, b"original evidence\n").unwrap();
        let mut pending = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        pending.write_all(b"replacement evidence\n").unwrap();

        let error = publish_leg(pending, &path).unwrap_err();

        assert!(error.to_string().contains("cannot publish native evidence"), "{error}");
        assert_eq!(fs::read(path).unwrap(), b"original evidence\n");
    }
}
