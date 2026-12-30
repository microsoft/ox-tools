// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Repo discovery and Cargo workspace introspection.
//!
//! Generation stays at the repository root. Cargo manifest discovery separately
//! locates the workspace whose root and member manifests receive managed regions.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use ohno::{AppError, IntoAppError as _, app_err, bail};
use toml_edit::DocumentMut;

use crate::io::{repository_path_string, resolve_with_io};

// PowerShell accepts these five characters as single-quote delimiters. Quoting
// only ASCII apostrophes would therefore leave typographic delimiters able to
// terminate a generated literal.
fn is_powershell_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn push_powershell_single_quoted(out: &mut String, value: &str) {
    out.push('\'');
    for ch in value.chars() {
        out.push(ch);
        if is_powershell_single_quote(ch) {
            out.push(ch);
        }
    }
    out.push('\'');
}

/// A discovered Cargo workspace.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// Workspace manifest relative to the repository root, with forward slashes.
    pub manifest_relpath: String,
    /// The `[workspace]` members. A multi-crate workspace has one entry per
    /// member crate; a single-crate repo (no `[workspace]` table) has **no**
    /// workspace members — its lint catalog goes into the root `Cargo.toml`
    /// directly rather than into per-member stubs.
    pub members: Vec<WorkspaceMember>,
    /// Whether the root `Cargo.toml` carries a `[workspace]` table.
    ///
    /// Multi-crate workspaces get
    /// `[workspace.lints]` with the catalog plus `[lints] workspace = true`
    /// in each member; single-crate repos get the catalog directly in
    /// `[lints]`.
    pub has_workspace_table: bool,
}

/// One workspace member.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceMember {
    /// Path to the member's `Cargo.toml`, relative to the repository root,
    /// with forward slashes.
    pub manifest_relpath: String,
}

impl Workspace {
    pub(crate) fn render(&self, body: &str) -> String {
        let directory = self.manifest_relpath.strip_suffix("/Cargo.toml").unwrap_or(".");
        let json_directory = serde_json::Value::String(directory.to_owned()).to_string();
        let just_setting = if directory == "." {
            String::new()
        } else {
            format!("set working-directory := {json_directory}\n")
        };
        let ancestors: Vec<_> = std::iter::successors(Some(directory), |path| path.rsplit_once('/').map(|(parent, _)| parent))
            .filter(|path| *path != ".")
            .collect();
        let glob_prefix = |directory: &str| directory.replace('[', "[[]").replace('*', "[*]").replace('?', "[?]");
        let trip_wires: String = ancestors
            .iter()
            .flat_map(|directory| {
                // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Delta trip wires are an unordered set of path patterns; reversing their emitted order does not change impact selection.")]
                [
                    ".cargo/**",
                    "clippy.toml",
                    "rust-toolchain",
                    "rust-toolchain.toml",
                    "rustfmt.toml",
                    "unstable-rustfmt.toml",
                ]
                .map(|path| format!("\n    {},", toml_edit::Value::from(format!("{}/{path}", glob_prefix(directory)))))
            })
            .collect();
        let cargo_inputs: String = ancestors
            .iter()
            .flat_map(|directory| {
                // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "The hashFiles inputs form an unordered set; reversing their emitted order does not change the cache fingerprint.")]
                [".cargo/config", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml"].map(|path| {
                    let directory = glob_prefix(directory);
                    format!(", './{}/{path}'", directory.replace('\'', "''"))
                })
            })
            .collect();
        let mut cargo_ancestors_ado = String::new();
        for directory in ancestors.iter().skip(1) {
            cargo_ancestors_ado.push_str(", (Join-Path $env:BUILD_SOURCESDIRECTORY ");
            push_powershell_single_quoted(&mut cargo_ancestors_ado, directory);
            cargo_ancestors_ado.push(')');
        }
        let toolchain_checks: String = ancestors
            .iter()
            .copied()
            .chain(std::iter::once(""))
            .flat_map(|directory| {
                ["rust-toolchain.toml", "rust-toolchain"].map(move |name| {
                    let path = if directory.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{directory}/{name}")
                    };
                    format!(
                        "if path_exists(justfile_directory() / {}) == \"true\" {{\n        \"\"\n    }} else ",
                        serde_json::Value::String(path)
                    )
                })
            })
            .collect();
        let ado_directory = serde_json::Value::String(format!("$(Build.SourcesDirectory)/{directory}")).to_string();
        let xml_directory = directory
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;");
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Recognition tokens are distinct and none prefixes another, so lookup order does not affect the selected replacement.")]
        let replacements = [
            // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "An empty recognition token matches without consuming input, so the rendering loop cannot advance.")]
            ("@ANVIL_WORKSPACE_DIR_JUST_SETTING@", just_setting.as_str()),
            // #[gamma::skip(literal.str_to_empty, tag = "outofmem", reason = "An empty recognition token consumes no input, so the rendering loop appends the JSON directory forever.")]
            ("@ANVIL_WORKSPACE_DIR_JSON@", json_directory.as_str()),
            // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "An empty recognition token matches without consuming input, so the rendering loop cannot advance.")]
            ("@ANVIL_WORKSPACE_DIR_TRIP_WIRES@", trip_wires.as_str()),
            // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "An empty recognition token matches without consuming input, so the rendering loop cannot advance.")]
            ("@ANVIL_WORKSPACE_CARGO_INPUTS@", cargo_inputs.as_str()),
            // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "An empty recognition token matches without consuming input, so the rendering loop cannot advance.")]
            ("@ANVIL_WORKSPACE_DIR_CARGO_ANCESTORS_ADO@", cargo_ancestors_ado.as_str()),
            ("@ANVIL_WORKSPACE_DIR_TOOLCHAIN_FILE_CHECKS@", toolchain_checks.as_str()),
            ("@ANVIL_WORKSPACE_DIR_ADO_JSON@", ado_directory.as_str()),
            // #[gamma::skip(literal.str_to_empty, tag = "timeout", reason = "An empty recognition token matches without consuming input, so the rendering loop cannot advance.")]
            ("@ANVIL_WORKSPACE_DIR_XML@", xml_directory.as_str()),
        ];
        let mut rendered = String::with_capacity(body.len());
        let mut remaining = body;
        while let Some(offset) = remaining.find("@ANVIL_WORKSPACE_") {
            rendered.push_str(&remaining[..offset]);
            remaining = &remaining[offset..];
            if let Some((token, value)) = replacements.iter().find(|(token, _)| remaining.starts_with(token)) {
                rendered.push_str(value);
                // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without consuming the recognized token, the same replacement repeats forever.")]
                remaining = &remaining[token.len()..];
            } else {
                rendered.push('@');
                // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "Without consuming the unrecognized marker prefix, the loop appends forever.")]
                // #[gamma::skip(literal.int_decrement, tag = "outofmem", reason = "Advancing by zero leaves the same unrecognized marker and appends forever.")]
                remaining = &remaining[1..];
            }
        }
        rendered.push_str(remaining);
        rendered
    }
}

/// Find the Git root without walking the repository contents.
///
/// Without Git, discovery retains the existing Cargo-root behavior.
///
/// # Errors
///
/// Returns path access failures, or an error when neither a Git root nor an
/// enclosing Cargo manifest can be found.
pub fn find_repository_root(start: &Path) -> Result<PathBuf, AppError> {
    find_repository_root_with(start, Path::canonicalize, Path::try_exists, find_workspace_root)
}

fn find_repository_root_with(
    start: &Path,
    canonicalize: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    exists: impl Fn(&Path) -> std::io::Result<bool>,
    workspace_root: impl FnOnce(&Path) -> Result<PathBuf, AppError>,
) -> Result<PathBuf, AppError> {
    let start = canonicalize(start).into_app_err_with(|| format!("cannot canonicalize start path '{}'", start.display()))?;
    for ancestor in start.ancestors() {
        let marker = ancestor.join(".git");
        if exists(&marker).into_app_err_with(|| format!("failed to probe Git marker {}", marker.display()))? {
            return Ok(ancestor.to_path_buf());
        }
    }
    workspace_root(&start)
}

/// Find the workspace root by walking up from `start`.
///
/// Returns the first ancestor directory whose `Cargo.toml` declares a
/// `[workspace]` table. If no such ancestor exists, falls back to the
/// nearest `Cargo.toml` (single-crate repo).
///
/// # Errors
///
/// Returns an error if no `Cargo.toml` is found at or above `start`.
pub fn find_workspace_root(start: &Path) -> Result<PathBuf, AppError> {
    let start = start
        .canonicalize()
        .into_app_err_with(|| format!("cannot canonicalize start path '{}'", start.display()))?;

    let mut nearest: Option<PathBuf> = None;
    for ancestor in start.ancestors() {
        let manifest = ancestor.join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&manifest).into_app_err_with(|| format!("failed to read {}", manifest.display()))?;
        let doc: DocumentMut = text
            .parse::<DocumentMut>()
            .into_app_err_with(|| format!("failed to parse {} as TOML", manifest.display()))?;
        if doc.get("workspace").is_some() {
            return Ok(ancestor.to_path_buf());
        }
        if nearest.is_none() {
            nearest = Some(ancestor.to_path_buf());
        }
    }

    nearest.ok_or_else(|| {
        app_err!(
            "no Cargo.toml found at or above '{}'; cargo-anvil must be run inside a Cargo workspace",
            start.display()
        )
    })
}

/// Load and parse the workspace at `root`.
///
/// # Errors
///
/// Returns an error if the manifest can't be read, parsed, or its
/// `[workspace] members` glob list can't be resolved.
#[cfg(test)]
pub fn load_workspace(root: &Path) -> Result<Workspace, AppError> {
    load_workspace_with_io(&crate::io::RepositoryIo::new(root))
}

pub(crate) fn load_workspace_with_io(io: &dyn crate::UpdateIo) -> Result<Workspace, AppError> {
    validate_workspace_paths(discover_workspace(io)?)
}

fn validate_workspace_paths(workspace: Workspace) -> Result<Workspace, AppError> {
    crate::manifest::ensure_contained(&workspace.manifest_relpath, "workspace manifest")?;
    // These sequences escape into the expression languages or YAML syntax used
    // by generated infrastructure: `${{`/`}}` break GitHub Actions and ADO
    // expressions, `$(` triggers ADO macro expansion in `pwsh: |` and
    // `workingDirectory:`, and `: ` or ` #` break the unquoted YAML plain scalar
    // in `setup-action.yml`.
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Forbidden path sequences are checked as an unordered set; reversing the check order rejects the same paths.")]
    for sequence in ["${{", "}}", "$(", ": ", " #"] {
        if workspace.manifest_relpath.contains(sequence) {
            bail!(
                "workspace manifest '{}' must not contain unsafe sequence '{sequence}'",
                workspace.manifest_relpath.escape_debug()
            );
        }
    }
    for member in &workspace.members {
        crate::manifest::ensure_contained(&member.manifest_relpath, "workspace member manifest")?;
    }
    Ok(workspace)
}

fn load_manifest_with_io(io: &dyn crate::UpdateIo, manifest: &Path, text: &str) -> Result<Workspace, AppError> {
    // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "Every discovered manifest ends with Cargo.toml, so Path::parent returns Some, including the empty parent of a root manifest.")]
    let root = manifest.parent().unwrap_or_else(|| Path::new(""));
    parse_workspace(root, text, |doc| {
        let exclusions = workspace_exclusions(doc, root)?;
        let mut explicit_members = Vec::new();
        let mut members = resolve_workspace_members_with(doc, |pattern, out| {
            let explicit_member = workspace_path(&root.join(pattern.trim_end_matches('/')))?;
            expand_member_pattern_using(
                root,
                pattern,
                out,
                |_| true,
                |parent| {
                    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The explicit pattern was normalized above, and each enumerated parent stays beneath that validated path.")]
                    let parent = workspace_path(parent)?;
                    let mut paths = Vec::new();
                    for entry in io.read_directory(&parent)?.unwrap_or_default() {
                        let path = parent.join(entry.name);
                        let manifest = path.join("Cargo.toml");
                        if entry.is_directory && io.read_directory(&manifest)?.is_none() && io.read_file(&manifest)?.is_some() {
                            paths.push(path);
                        }
                    }
                    Ok(paths)
                },
                // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Literal member paths were normalized as explicit_member above before expansion checks their manifests.")]
                |path| Ok(io.read_file(&workspace_path(path)?)?.is_some()),
            )?;
            explicit_members.push(explicit_member);
            Ok(())
        })?;
        for member in &mut members {
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Expansion already validated each literal manifest or glob parent; appending a child filename cannot escape that validated repository path.")]
            member.manifest_relpath = repository_path_string(&workspace_path(&root.join(&member.manifest_relpath))?)?;
        }
        if doc.get("package").is_some() {
            members.push(WorkspaceMember {
                manifest_relpath: repository_path_string(manifest)?,
            });
        }
        members.retain(|member| !workspace_excludes(&exclusions, &explicit_members, Path::new(&member.manifest_relpath)));
        include_path_dependency_members(io, doc, root, &exclusions, &explicit_members, &mut members)?;
        Ok(members)
    })
}

fn workspace_exclusions(doc: &DocumentMut, root: &Path) -> Result<Vec<PathBuf>, AppError> {
    let Some(exclude) = doc.get("workspace").and_then(|workspace| workspace.get("exclude")) else {
        return Ok(Vec::new());
    };
    exclude
        .as_array()
        .ok_or_else(|| app_err!("[workspace] `exclude` must be an array"))?
        .iter()
        .map(|entry| {
            let directory = entry.as_str().ok_or_else(|| app_err!("`exclude` entries must be strings"))?;
            workspace_path(&root.join(directory))
        })
        .collect()
}

fn workspace_excludes(exclusions: &[PathBuf], explicit_members: &[PathBuf], manifest: &Path) -> bool {
    if explicit_members.iter().any(|member| manifest.starts_with(member)) {
        return false;
    }
    exclusions.iter().any(|directory| manifest.starts_with(directory))
}

fn include_path_dependency_members(
    io: &dyn crate::UpdateIo,
    workspace: &DocumentMut,
    root: &Path,
    exclusions: &[PathBuf],
    explicit_members: &[PathBuf],
    members: &mut Vec<WorkspaceMember>,
) -> Result<(), AppError> {
    let mut seen = std::collections::BTreeSet::new();
    members.retain(|member| seen.insert(member.manifest_relpath.clone()));
    let mut index = 0;
    while index < members.len() {
        let manifest = Path::new(&members[index].manifest_relpath);
        let directory = manifest.parent().expect("member paths end with Cargo.toml");
        let text = io
            .read_file(manifest)?
            .ok_or_else(|| app_err!("workspace member manifest is missing: {}", manifest.display()))?;
        let doc = text
            .parse::<DocumentMut>()
            .into_app_err_with(|| format!("failed to parse {} as TOML", manifest.display()))?;
        let dependencies = path_dependencies(&doc, workspace, directory, root)?;
        for path in dependencies {
            // External path dependencies remain dependencies, not manifests to edit.
            let Some(path) = normalize_repository_path(&path.join("Cargo.toml")) else {
                continue;
            };
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Dependency paths come from UTF-8 TOML strings and previously validated UTF-8 member paths; joining and normalizing cannot introduce invalid native encoding.")]
            let relpath = repository_path_string(&path)?;
            // #[gamma::skip(cond.always_false, tag = "timeout", reason = "Without the revisit guard, cyclic path dependencies append each other to the work queue forever.")]
            if seen.contains(&relpath) {
                // #[gamma::skip(loop.delete_continue, tag = "timeout", reason = "Revisited dependencies must not be appended again or a dependency cycle grows the work queue forever.")]
                continue;
            }
            if workspace_excludes(exclusions, explicit_members, &path) {
                continue;
            }
            let text = io
                .read_file(&path)?
                .ok_or_else(|| app_err!("path dependency manifest is missing: {}", path.display()))?;
            let dependency = text
                .parse::<DocumentMut>()
                .into_app_err_with(|| format!("failed to parse {} as TOML", path.display()))?;
            let directory = path.parent().expect("dependency paths end with Cargo.toml");
            let belongs = if let Some(explicit) = dependency
                .get("package")
                .and_then(|package| package.get("workspace"))
                .and_then(toml_edit::Item::as_str)
            {
                normalize_repository_path(&directory.join(explicit)).as_deref() == Some(root)
            } else {
                directory.starts_with(root) && dependency.get("workspace").is_none()
            };
            if belongs {
                // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Recording each dependency is required to stop cyclic dependencies from appending each other forever.")]
                seen.insert(relpath.clone());
                members.push(WorkspaceMember { manifest_relpath: relpath });
            }
        }
        // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Removing the cursor advance or reducing it to zero processes the same queued member forever.")]
        index += 1;
    }
    Ok(())
}

fn path_dependencies(doc: &DocumentMut, workspace: &DocumentMut, directory: &Path, root: &Path) -> Result<Vec<PathBuf>, AppError> {
    let targets = doc
        .get("target")
        .and_then(toml_edit::Item::as_table_like)
        .into_iter()
        .flat_map(|targets| targets.iter().filter_map(|(_, target)| target.as_table_like()));
    let mut paths = Vec::new();
    for package in std::iter::once(doc.as_table() as &dyn toml_edit::TableLike).chain(targets) {
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Every dependency section contributes to the same deduplicated member set; section order changes neither membership nor generated manifest contents.")]
        for (kind, legacy) in [
            ("dependencies", None),
            ("dev-dependencies", Some("dev_dependencies")),
            ("build-dependencies", Some("build_dependencies")),
        ] {
            let Some(dependencies) = package
                .get(kind)
                .or_else(|| legacy.and_then(|legacy| package.get(legacy)))
                .and_then(toml_edit::Item::as_table_like)
            else {
                continue;
            };
            for (name, dependency) in dependencies.iter() {
                let (dependency, base) = if dependency.get("workspace").and_then(toml_edit::Item::as_bool) == Some(true) {
                    let inherited = workspace
                        .get("workspace")
                        .and_then(|workspace| workspace.get("dependencies"))
                        .and_then(|dependencies| dependencies.get(name))
                        .ok_or_else(|| app_err!("inherited dependency '{name}' is missing from [workspace.dependencies]"))?;
                    (inherited, root)
                } else {
                    (dependency, directory)
                };
                if let Some(path) = dependency.get("path").and_then(toml_edit::Item::as_str) {
                    paths.push(base.join(path));
                }
            }
        }
    }
    Ok(paths)
}

fn normalize_repository_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(component) => normalized.push(component),
            Component::CurDir => {}
            Component::ParentDir if normalized.pop() => {}
            _ => return None,
        }
    }
    Some(normalized)
}

fn workspace_path(path: &Path) -> Result<PathBuf, AppError> {
    normalize_repository_path(path).ok_or_else(|| app_err!("workspace path escapes the repository: {}", path.display()))
}

fn discover_workspace(io: &dyn crate::UpdateIo) -> Result<Workspace, AppError> {
    if let Some(text) = io.read_file(Path::new("Cargo.toml"))? {
        return load_manifest_with_io(io, Path::new("Cargo.toml"), &text);
    }
    let mut manifests = io.cargo_manifests()?;
    manifests.sort();
    manifests.dedup();
    let mut workspaces = Vec::new();
    let mut packages = Vec::new();
    for path in manifests {
        if path.file_name() != Some(OsStr::new("Cargo.toml"))
            || path.components().any(|component| !matches!(component, Component::Normal(_)))
        {
            bail!("invalid repository-relative Cargo manifest path: {}", path.display());
        }
        let Some(text) = io.read_file(&path)? else {
            continue; // Git also lists tracked files deleted in the working tree.
        };
        let doc = text
            .parse::<DocumentMut>()
            .into_app_err_with(|| format!("failed to parse {} as TOML", path.display()))?;
        if doc.get("workspace").is_some() {
            workspaces.push((path, text));
        } else if doc.get("package").is_some() {
            packages.push((path, text));
        }
    }
    if let [(manifest, text)] = workspaces.as_slice() {
        let workspace = load_manifest_with_io(io, manifest, text)?;
        packages.retain(|(path, _)| !workspace.members.iter().any(|member| Path::new(&member.manifest_relpath) == path));
        if !packages.is_empty() {
            let members = workspace
                .members
                .iter()
                .map(|member| resolve_with_io(io, Path::new(""), &member.manifest_relpath))
                .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
            let mut independent = Vec::new();
            for package in packages {
                let identity = resolve_with_io(io, Path::new(""), &repository_path_string(&package.0)?)?;
                if !members.contains(&identity) {
                    independent.push(package);
                }
            }
            packages = independent;
        }
        if packages.is_empty() {
            return Ok(workspace);
        }
        workspaces.extend(packages);
    } else if workspaces.is_empty() {
        workspaces = packages;
    }
    let mut candidates = workspaces;
    if candidates.len() == 1 {
        let (manifest, text) = candidates.remove(0);
        return load_manifest_with_io(io, &manifest, &text);
    }
    if candidates.is_empty() {
        bail!("no Cargo.toml at the repository root or in the repository's Cargo manifest inventory");
    }
    bail!(
        "multiple Cargo workspaces found; refusing to choose between: {}",
        candidates
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn parse_workspace(
    root: &Path,
    text: &str,
    resolve_members: impl FnOnce(&DocumentMut) -> Result<Vec<WorkspaceMember>, AppError>,
) -> Result<Workspace, AppError> {
    let manifest_path = root.join("Cargo.toml");
    let doc: DocumentMut = text
        .parse::<DocumentMut>()
        .into_app_err_with(|| format!("failed to parse {} as TOML", manifest_path.display()))?;

    let has_workspace_table = doc.get("workspace").is_some();
    let members = if has_workspace_table {
        let resolved = resolve_members(&doc)?;
        if resolved.is_empty() {
            bail!(
                "workspace at {} resolved to zero members; check `members` in {}",
                if root.as_os_str().is_empty() {
                    "the repository root".to_owned()
                } else {
                    root.display().to_string()
                },
                manifest_path.display()
            );
        }
        resolved
    } else if doc.get("package").is_some() {
        // A single-crate repo has no *workspace* members. Its lint catalog
        // goes directly into the root `Cargo.toml` via a
        // `HostSelector::SingleCrateCargoToml` region, not a per-member stub.
        Vec::new()
    } else {
        bail!(
            "{} has neither [workspace] nor [package] — not a recognizable Cargo manifest",
            manifest_path.display()
        );
    };

    Ok(Workspace {
        manifest_relpath: repository_path_string(&manifest_path)?,
        members,
        has_workspace_table,
    })
}

fn resolve_workspace_members_with(
    doc: &DocumentMut,
    mut expand: impl FnMut(&str, &mut Vec<WorkspaceMember>) -> Result<(), AppError>,
) -> Result<Vec<WorkspaceMember>, AppError> {
    let Some(members_item) = doc.get("workspace").and_then(|w| w.get("members")) else {
        if doc.get("package").is_some() {
            return Ok(Vec::new());
        }
        bail!("[workspace] is missing the `members` array");
    };

    let array = members_item
        .as_array()
        .ok_or_else(|| app_err!("[workspace] `members` must be an array"))?;

    let mut out = Vec::new();
    for entry in array {
        let pattern = entry.as_str().ok_or_else(|| app_err!("`members` entries must be strings"))?;
        expand(pattern, &mut out)?;
    }

    // De-duplicate by relpath while preserving discovery order.
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|m| seen.insert(m.manifest_relpath.clone()));
    Ok(out)
}

#[cfg(test)]
fn member_directory_entries(entries: std::io::Result<std::fs::ReadDir>, parent_path: &Path) -> Result<Vec<std::path::PathBuf>, AppError> {
    member_paths(
        entries
            .into_app_err_with(|| format!("failed to read directory {}", parent_path.display()))?
            .map(|entry| entry.map(|entry| entry.path())),
        parent_path,
    )
}

#[cfg(test)]
fn member_paths(
    entries: impl IntoIterator<Item = std::io::Result<std::path::PathBuf>>,
    parent_path: &Path,
) -> Result<Vec<std::path::PathBuf>, AppError> {
    let paths = entries
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .into_app_err_with(|| format!("failed to enumerate directory {}", parent_path.display()))?;
    Ok(paths
        .into_iter()
        .filter(|path| path.is_dir())
        .filter(|path| path.join("Cargo.toml").is_file())
        .collect())
}

#[cfg(test)]
fn expand_member_pattern_with(
    root: &Path,
    pattern: &str,
    out: &mut Vec<WorkspaceMember>,
    is_dir: impl FnOnce(&Path) -> bool,
    entries: impl FnOnce(&Path) -> Result<Vec<std::path::PathBuf>, AppError>,
) -> Result<(), AppError> {
    expand_member_pattern_using(root, pattern, out, is_dir, entries, |path| Ok(path.is_file()))
}

/// Expand a literal member or a single trailing `/*`, using injected I/O.
fn expand_member_pattern_using(
    root: &Path,
    pattern: &str,
    out: &mut Vec<WorkspaceMember>,
    is_dir: impl FnOnce(&Path) -> bool,
    entries: impl FnOnce(&Path) -> Result<Vec<PathBuf>, AppError>,
    is_manifest: impl FnOnce(&Path) -> Result<bool, AppError>,
) -> Result<(), AppError> {
    let pattern = pattern.trim_end_matches('/');
    if pattern.is_empty() {
        bail!("workspace member pattern is empty");
    }

    if let Some(parent) = pattern.strip_suffix("/*") {
        let parent_path = root.join(parent);
        if !is_dir(&parent_path) {
            // Pattern with no matches is not an error — Cargo itself tolerates this.
            return Ok(());
        }
        let mut entries = entries(&parent_path)?;
        entries.sort_by_key(|path| path.file_name().map(OsStr::to_os_string));
        for entry in entries {
            let name = entry.file_name().expect("read_dir child paths always have a final path component");
            let name_str = member_name(name, &parent_path)?;
            let relpath = format!("{parent}/{name_str}/Cargo.toml");
            out.push(WorkspaceMember {
                manifest_relpath: normalize_relpath(&relpath),
            });
        }
        return Ok(());
    }

    if pattern.contains('*') {
        bail!("unsupported glob pattern in workspace members: '{pattern}' (only a trailing '/*' is supported)");
    }

    let manifest = root.join(pattern).join("Cargo.toml");
    if !is_manifest(&manifest)? {
        bail!("workspace member '{pattern}' has no Cargo.toml at {}", manifest.display());
    }
    out.push(WorkspaceMember {
        manifest_relpath: normalize_relpath(&format!("{pattern}/Cargo.toml")),
    });
    Ok(())
}

fn member_name<'a>(name: &'a OsStr, parent_path: &Path) -> Result<&'a str, AppError> {
    name.to_str()
        .ok_or_else(|| app_err!("non-UTF-8 directory name in {}", parent_path.display()))
}

fn normalize_relpath(relpath: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for component in Path::new(relpath).components() {
        match component {
            Component::Normal(s) => {
                parts.push(
                    s.to_str()
                        .expect("ASCII path separators preserve the UTF-8 input's component encoding"),
                );
            }
            Component::ParentDir => parts.push(".."),
            _ => {}
        }
    }
    parts.join("/")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt as _;

    use tempfile::TempDir;

    use super::*;

    struct ManifestInventory<'a> {
        entries: &'a [(&'a str, Option<&'a str>)],
    }

    #[test]
    fn portable_workspace_paths_return_manifest_specific_errors_on_every_platform() {
        let invalid = "rust\\literal/Cargo.toml";
        for invalid_member in [false, true] {
            let workspace = Workspace {
                manifest_relpath: if invalid_member { "Cargo.toml" } else { invalid }.to_owned(),
                members: if invalid_member {
                    vec![WorkspaceMember {
                        manifest_relpath: invalid.to_owned(),
                    }]
                } else {
                    Vec::new()
                },
                has_workspace_table: invalid_member,
            };
            let error = validate_workspace_paths(workspace).unwrap_err();
            let context = if invalid_member {
                "workspace member manifest"
            } else {
                "workspace manifest"
            };
            assert_eq!(
                error.message(),
                format!("{context} '{invalid}' must be a relative path inside the repository")
            );
        }
    }

    #[test]
    fn workspace_paths_reject_controls_and_unicode_line_breaks() {
        for character in ['\r', '\n', '\0', '\u{2028}', '\u{2029}'] {
            for invalid_member in [false, true] {
                let path = format!("unsafe{character}Cargo.toml");
                let workspace = Workspace {
                    manifest_relpath: if invalid_member { "Cargo.toml" } else { &path }.to_owned(),
                    members: if invalid_member {
                        vec![WorkspaceMember {
                            manifest_relpath: path.clone(),
                        }]
                    } else {
                        Vec::new()
                    },
                    has_workspace_table: invalid_member,
                };
                let error = validate_workspace_paths(workspace).unwrap_err();
                let context = if invalid_member {
                    "workspace member manifest"
                } else {
                    "workspace manifest"
                };
                assert_eq!(
                    error.message(),
                    format!(
                        "{context} '{}' must not contain control characters or line breaks",
                        path.escape_debug()
                    )
                );
            }
        }
    }

    #[test]
    fn workspace_manifest_rejects_ci_and_yaml_delimiters() {
        for sequence in ["${{", "}}", "$(", ": ", " #"] {
            let path = format!("nested/{sequence}/Cargo.toml");
            let workspace = Workspace {
                manifest_relpath: path.clone(),
                members: Vec::new(),
                has_workspace_table: false,
            };
            let error = validate_workspace_paths(workspace).unwrap_err();
            assert_eq!(
                error.message(),
                format!(
                    "workspace manifest '{}' must not contain unsafe sequence '{sequence}'",
                    path.escape_debug()
                )
            );
        }
    }

    #[test]
    fn workspace_manifest_accepts_benign_expression_and_yaml_characters() {
        let path = "nested/$:{#}'‘’‚‛{}/Cargo.toml".to_owned();
        let workspace = Workspace {
            manifest_relpath: path.clone(),
            members: Vec::new(),
            has_workspace_table: false,
        };
        assert_eq!(validate_workspace_paths(workspace).unwrap().manifest_relpath, path);
    }

    #[test]
    fn exact_inventory_members_do_not_require_directory_enumeration() {
        let io = ManifestInventory {
            entries: &[
                ("rust/Cargo.toml", Some("[workspace]\nmembers = ['app', 'util']\n")),
                ("rust/app/Cargo.toml", Some("[package]\nname = 'app'\n")),
                ("rust/util/Cargo.toml", Some("[package]\nname = 'util'\n")),
            ],
        };
        let workspace = load_workspace_with_io(&io).unwrap();
        assert_eq!(
            workspace.members,
            vec![
                WorkspaceMember {
                    manifest_relpath: "rust/app/Cargo.toml".to_owned(),
                },
                WorkspaceMember {
                    manifest_relpath: "rust/util/Cargo.toml".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn workspace_rendering_escapes_literal_glob_metacharacters() {
        let workspace = Workspace {
            manifest_relpath: "rust*?/Cargo.toml".to_owned(),
            members: Vec::new(),
            has_workspace_table: false,
        };
        let delta = workspace.render("trip-wires = [@ANVIL_WORKSPACE_DIR_TRIP_WIRES@\n]");
        let document = delta.parse::<DocumentMut>().unwrap();
        let patterns = document["trip-wires"].as_array().unwrap();
        assert!(patterns.iter().all(|pattern| pattern.as_str().unwrap().starts_with("rust[*][?]/")));
        assert!(
            workspace
                .render("@ANVIL_WORKSPACE_CARGO_INPUTS@")
                .contains("'./rust[*][?]/.cargo/config.toml'")
        );
    }

    #[test]
    fn workspace_rendering_escapes_powershell_single_quote_delimiters() {
        let directory = "team'‘’‚‛s/rust";
        let workspace = Workspace {
            manifest_relpath: format!("{directory}/Cargo.toml"),
            members: Vec::new(),
            has_workspace_table: false,
        };
        assert_eq!(
            workspace.render("@ANVIL_WORKSPACE_DIR_CARGO_ANCESTORS_ADO@"),
            ", (Join-Path $env:BUILD_SOURCESDIRECTORY 'team''‘‘’’‚‚‛‛s')"
        );
    }

    #[test]
    fn nested_workspace_rendering_escapes_downstream_xml_attributes() {
        let workspace = Workspace {
            manifest_relpath: "sources/Rust & <tool> \"quoted\" 'single'/Cargo.toml".to_owned(),
            members: Vec::new(),
            has_workspace_table: false,
        };
        assert_eq!(
            workspace.render("<Workspace path=\"@ANVIL_WORKSPACE_DIR_XML@\" />"),
            "<Workspace path=\"sources/Rust &amp; &lt;tool&gt; &quot;quoted&quot; &apos;single&apos;\" />"
        );
    }

    #[test]
    fn workspace_rendering_does_not_interpret_tokens_in_path_data() {
        let workspace = Workspace {
            manifest_relpath: "tools/@ANVIL_WORKSPACE_DIR_XML@/Cargo.toml".to_owned(),
            members: Vec::new(),
            has_workspace_table: false,
        };
        assert_eq!(
            workspace.render("@ANVIL_WORKSPACE_DIR_JSON@\n@ANVIL_WORKSPACE_DIR_JUST_SETTING@@ANVIL_WORKSPACE_UNKNOWN@"),
            "\"tools/@ANVIL_WORKSPACE_DIR_XML@\"\nset working-directory := \"tools/@ANVIL_WORKSPACE_DIR_XML@\"\n@ANVIL_WORKSPACE_UNKNOWN@"
        );
    }

    #[test]
    fn repository_discovery_prefers_git_markers_and_preserves_metadata_errors() {
        let root = Path::new("repository");
        let start = root.join("rust/src");
        let canonicalize = |path: &Path| {
            assert_eq!(path, start);
            Ok(start.clone())
        };
        assert_eq!(
            find_repository_root_with(
                &start,
                canonicalize,
                |path| {
                    assert!([start.join(".git"), root.join("rust/.git"), root.join(".git")].contains(&path.to_path_buf()));
                    Ok(path == root.join(".git"))
                },
                |_| panic!("Git discovery must not consult Cargo"),
            )
            .unwrap(),
            root
        );
        assert_eq!(
            find_repository_root_with(
                &start,
                canonicalize,
                |path| {
                    assert!(start.ancestors().any(|ancestor| ancestor.join(".git") == path));
                    Ok(false)
                },
                |path| {
                    assert_eq!(path, start);
                    Ok(root.join("rust"))
                },
            )
            .unwrap(),
            root.join("rust")
        );
        let error = find_repository_root_with(
            &start,
            canonicalize,
            |_| Err(std::io::ErrorKind::PermissionDenied.into()),
            |_| panic!("metadata errors must not fall through to Cargo"),
        )
        .unwrap_err();
        assert_eq!(
            error.find_source::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let error = find_repository_root_with(
            &start,
            |_| Err(std::io::ErrorKind::NotFound.into()),
            |_| panic!("canonicalization must precede metadata queries"),
            |_| panic!("canonicalization errors must not fall through to Cargo"),
        )
        .unwrap_err();
        assert_eq!(error.find_source::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn member_loading_normalizes_and_deduplicates_workspace_paths() {
        let io = ManifestInventory {
            entries: &[("rust/app/Cargo.toml", Some("[package]\nname = 'app'\n"))],
        };
        let workspace = load_manifest_with_io(&io, Path::new("rust/Cargo.toml"), "[workspace]\nmembers = ['app', './app']\n").unwrap();
        assert_eq!(
            workspace.members,
            [WorkspaceMember {
                manifest_relpath: "rust/app/Cargo.toml".to_owned()
            }]
        );
    }

    #[test]
    fn implicit_workspace_package_paths_are_normalized_for_native_inventory_paths() {
        let text = "[package]\nname = 'root'\n[workspace]\nmembers = []\n";
        for (directory, expected) in [("", "Cargo.toml"), ("rust", "rust/Cargo.toml")] {
            let manifest = Path::new(directory).join("Cargo.toml");
            let io = ManifestInventory {
                entries: &[(manifest.to_str().unwrap(), Some(text))],
            };
            let workspace = load_workspace_with_io(&io).unwrap();
            assert_eq!(workspace.manifest_relpath, expected);
            assert_eq!(
                workspace.members,
                [WorkspaceMember {
                    manifest_relpath: expected.to_owned()
                }]
            );
        }
    }

    #[test]
    fn glob_and_exclusion_paths_cannot_escape_the_repository() {
        let io = ManifestInventory { entries: &[] };
        for manifest in [
            "[workspace]\nmembers = ['../../outside/*']\n",
            "[workspace]\nmembers = []\nexclude = ['../../outside']\n",
        ] {
            let error = load_manifest_with_io(&io, Path::new("rust/Cargo.toml"), manifest).unwrap_err();
            assert!(
                error
                    .to_string()
                    .replace('\\', "/")
                    .starts_with("workspace path escapes the repository: rust/../../outside"),
                "{error}"
            );
        }
        let error = load_manifest_with_io(&io, Path::new("rust/Cargo.toml"), "[workspace]\nmembers = ['/*']\n").unwrap_err();
        assert!(error.message().starts_with("workspace path escapes the repository:"), "{error}");
    }

    #[test]
    fn workspace_exclusions_preserve_case_component_and_hidden_directory_semantics() {
        for (exclude, manifest, excluded) in [
            ("vendor/tool", "vendor/TOOL/Cargo.toml", false),
            ("vendor/*/tool", "vendor/a/b/tool/Cargo.toml", false),
            ("vendor/*", "vendor/.hidden/Cargo.toml", false),
            ("vendor", "vendor/.hidden/Cargo.toml", true),
            ("vendor/[tool]", "vendor/[tool]/Cargo.toml", true),
            ("vendor/[tool]", "vendor/t/Cargo.toml", false),
            ("vendor/excluded", "vendor/excluded/Cargo.toml", true),
        ] {
            let doc = format!("[workspace]\nexclude = ['{exclude}']\n").parse::<DocumentMut>().unwrap();
            let exclusions = workspace_exclusions(&doc, Path::new("")).unwrap();
            assert_eq!(
                workspace_excludes(&exclusions, &[], Path::new(manifest)),
                excluded,
                "{exclude}: {manifest}"
            );
        }
    }

    #[test]
    fn dependency_traversal_continues_after_cycles_exclusions_and_independent_workspaces() {
        let workspace = "[workspace]\nmembers = ['app']\nexclude = ['vendor']\n"
            .parse::<DocumentMut>()
            .unwrap();
        let io = ManifestInventory {
            entries: &[
                (
                    "rust/app/Cargo.toml",
                    Some(
                        "[package]\nname = 'app'\n[dependencies]\ncycle = {path = '.'}\nescaped = {path = '../../../outside'}\nexcluded = {path = '../vendor/drop'}\nexternal = {path = '../../other'}\nseparate = {path = '../separate'}\nutil = {path = '../util'}\n",
                    ),
                ),
                ("other/Cargo.toml", Some("[package]\nname = 'other'\n")),
                (
                    "rust/separate/Cargo.toml",
                    Some("[workspace]\nmembers = []\n[package]\nname = 'separate'\n"),
                ),
                ("rust/util/Cargo.toml", Some("[package]\nname = 'util'\n")),
            ],
        };
        let exclusions = workspace_exclusions(&workspace, Path::new("rust")).unwrap();
        let mut members = vec![
            WorkspaceMember {
                manifest_relpath: "rust/app/Cargo.toml".to_owned(),
            },
            WorkspaceMember {
                manifest_relpath: "rust/app/Cargo.toml".to_owned(),
            },
        ];
        include_path_dependency_members(&io, &workspace, Path::new("rust"), &exclusions, &[], &mut members).unwrap();
        assert_eq!(
            members,
            [
                WorkspaceMember {
                    manifest_relpath: "rust/app/Cargo.toml".to_owned()
                },
                WorkspaceMember {
                    manifest_relpath: "rust/util/Cargo.toml".to_owned()
                },
            ]
        );
    }

    impl crate::UpdateIo for ManifestInventory<'_> {
        fn cargo_manifests(&self) -> Result<Vec<PathBuf>, AppError> {
            Ok(self.entries.iter().map(|(path, _)| PathBuf::from(path)).collect())
        }

        fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
            let entry = self.entries.iter().find(|(name, _)| Path::new(name) == path);
            if path == Path::new("Cargo.toml") && entry.is_none() {
                return Ok(None);
            }
            let (_, text) = entry.expect("all non-root reads are scripted");
            Ok(text.map(str::to_owned))
        }

        fn read_directory(&self, _: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
            panic!("manifest parsing does not enumerate directories");
        }

        fn write_file(&mut self, _: &Path, _: &str) -> Result<(), AppError> {
            panic!("manifest parsing must not mutate files");
        }

        fn remove_file(&mut self, _: &Path) -> std::io::Result<()> {
            panic!("manifest parsing must not remove files");
        }
    }

    #[test]
    fn manifest_inventory_rejects_invalid_entries_and_ignores_deleted_or_unrelated_manifests() {
        for (path, text, expected) in [
            (
                "nested/not-a-manifest",
                None,
                "invalid repository-relative Cargo manifest path: nested/not-a-manifest",
            ),
            (
                "../Cargo.toml",
                None,
                "invalid repository-relative Cargo manifest path: ../Cargo.toml",
            ),
            (
                "deleted/Cargo.toml",
                None,
                "no Cargo.toml at the repository root or in the repository's Cargo manifest inventory",
            ),
            (
                "unrelated/Cargo.toml",
                Some("[metadata]\nvalue = 1\n"),
                "no Cargo.toml at the repository root or in the repository's Cargo manifest inventory",
            ),
        ] {
            let io = ManifestInventory { entries: &[(path, text)] };
            let error = discover_workspace(&io).unwrap_err();
            assert_eq!(error.message().replace('\\', "/"), expected);
        }
        let invalid = "not = [valid TOML";
        let io = ManifestInventory {
            entries: &[("broken/Cargo.toml", Some(invalid))],
        };
        let error = discover_workspace(&io).unwrap_err();
        assert_eq!(
            error.find_source::<toml_edit::TomlError>().unwrap().to_string(),
            invalid.parse::<DocumentMut>().unwrap_err().to_string()
        );
    }

    #[test]
    fn dependency_member_loading_reports_missing_or_invalid_member_manifests() {
        let workspace = "[workspace]\nmembers = [\"member\"]\n".parse::<DocumentMut>().unwrap();
        for (text, expected) in [
            (None, Some("workspace member manifest is missing: rust/member/Cargo.toml")),
            (Some("not = [valid TOML"), None),
        ] {
            let io = ManifestInventory {
                entries: &[("rust/member/Cargo.toml", text)],
            };
            let mut members = vec![WorkspaceMember {
                manifest_relpath: "rust/member/Cargo.toml".to_owned(),
            }];
            let error = include_path_dependency_members(&io, &workspace, Path::new("rust"), &[], &[], &mut members).unwrap_err();
            if let Some(expected) = expected {
                assert_eq!(error.message().replace('\\', "/"), expected);
            } else {
                assert_eq!(
                    error.find_source::<toml_edit::TomlError>().unwrap().to_string(),
                    text.unwrap().parse::<DocumentMut>().unwrap_err().to_string()
                );
            }
        }
    }

    #[test]
    fn dependency_member_loading_preserves_invalid_dependency_errors() {
        let invalid = "not = [valid TOML";
        let workspace = "[workspace]\nmembers = [\"member\"]\n".parse::<DocumentMut>().unwrap();
        let io = ManifestInventory {
            entries: &[
                (
                    "rust/member/Cargo.toml",
                    Some("[package]\nname = \"member\"\n[dependencies]\nutil = { path = \"../util\" }\n"),
                ),
                ("rust/util/Cargo.toml", Some(invalid)),
            ],
        };
        let mut members = vec![WorkspaceMember {
            manifest_relpath: "rust/member/Cargo.toml".to_owned(),
        }];
        let error = include_path_dependency_members(&io, &workspace, Path::new("rust"), &[], &[], &mut members).unwrap_err();
        assert_eq!(
            error.find_source::<toml_edit::TomlError>().unwrap().to_string(),
            invalid.parse::<DocumentMut>().unwrap_err().to_string()
        );
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn discovers_single_crate_workspace() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            r#"[package]
name = "demo"
version = "0.1.0"
"#,
        );
        write(&root.join("src/lib.rs"), "");

        let found = find_workspace_root(&root.join("src")).unwrap();
        assert_eq!(found.canonicalize().unwrap(), root.canonicalize().unwrap());

        let ws = load_workspace(&found).unwrap();
        assert!(!ws.has_workspace_table);
        assert!(ws.members.is_empty(), "a single-crate repo has no workspace members");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn discovers_glob_workspace() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            r#"[workspace]
resolver = "2"
members = ["crates/*"]
"#,
        );
        write(&root.join("crates/alpha/Cargo.toml"), "[package]\nname='a'\nversion='0.1.0'\n");
        write(&root.join("crates/beta/Cargo.toml"), "[package]\nname='b'\nversion='0.1.0'\n");
        // Non-crate directory in the glob target — should be ignored.
        write(&root.join("crates/notacrate/README.md"), "no manifest");

        let ws = load_workspace(root).unwrap();
        assert!(ws.has_workspace_table);
        let paths: Vec<_> = ws.members.iter().map(|m| m.manifest_relpath.as_str()).collect();
        assert_eq!(paths, vec!["crates/alpha/Cargo.toml", "crates/beta/Cargo.toml"]);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn discovers_explicit_members() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            r#"[workspace]
members = ["alpha", "nested/beta"]
"#,
        );
        write(&root.join("alpha/Cargo.toml"), "[package]\nname='a'\nversion='0.1.0'\n");
        write(&root.join("nested/beta/Cargo.toml"), "[package]\nname='b'\nversion='0.1.0'\n");

        let ws = load_workspace(root).unwrap();
        let paths: Vec<_> = ws.members.iter().map(|m| m.manifest_relpath.as_str()).collect();
        assert_eq!(paths, vec!["alpha/Cargo.toml", "nested/beta/Cargo.toml"]);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn walks_up_to_workspace_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            r#"[workspace]
members = ["crates/alpha"]
"#,
        );
        write(&root.join("crates/alpha/Cargo.toml"), "[package]\nname='a'\nversion='0.1.0'\n");
        write(&root.join("crates/alpha/src/lib.rs"), "");

        // Starting deep inside a member should still find the workspace root.
        let found = find_workspace_root(&root.join("crates/alpha/src")).unwrap();
        assert_eq!(found.canonicalize().unwrap(), root.canonicalize().unwrap());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn nearest_package_manifest_wins_when_no_workspace_exists() {
        let tmp = TempDir::new().unwrap();
        let outer = tmp.path();
        let inner = outer.join("nested");
        write(&outer.join("Cargo.toml"), "[package]\nname='outer'\nversion='0.1.0'\n");
        write(&inner.join("Cargo.toml"), "[package]\nname='inner'\nversion='0.1.0'\n");
        write(&inner.join("src/lib.rs"), "");

        let found = find_workspace_root(&inner.join("src")).unwrap();
        assert_eq!(found.canonicalize().unwrap(), inner.canonicalize().unwrap());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn errors_when_no_cargo_toml_above() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(&root.join("foo/bar.txt"), "");
        let err = find_workspace_root(&root.join("foo")).unwrap_err();
        assert!(err.to_string().contains("no Cargo.toml"));
    }

    #[cfg_attr(miri, ignore = "canonicalizes a missing path; miri isolation forbids it")]
    #[test]
    fn nonexistent_start_path_returns_an_error_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        find_workspace_root(&tmp.path().join("missing")).unwrap_err();
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn malformed_manifests_return_errors_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("Cargo.toml"), "not = [valid");
        find_workspace_root(tmp.path()).unwrap_err();
        load_workspace(tmp.path()).unwrap_err();
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn invalid_utf8_manifest_returns_errors_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), [0xff]).unwrap();
        find_workspace_root(tmp.path()).unwrap_err();
        load_workspace(tmp.path()).unwrap_err();
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn errors_when_explicit_member_missing() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            r#"[workspace]
members = ["alpha"]
"#,
        );
        let err = load_workspace(root).unwrap_err();
        assert!(err.to_string().contains("has no Cargo.toml"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn unsupported_glob_pattern_errors() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            r#"[workspace]
members = ["cra*tes"]
"#,
        );
        let err = load_workspace(root).unwrap_err();
        assert!(err.to_string().contains("unsupported glob pattern"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn malformed_members_shapes_return_errors() {
        for (manifest, expected) in [
            ("[workspace]\n", "missing the `members` array"),
            ("[workspace]\nmembers = \"alpha\"\n", "`members` must be an array"),
            ("[workspace]\nmembers = [1]\n", "`members` entries must be strings"),
            (
                "[package]\nname = 'root'\n[workspace]\nmembers = 'alpha'\n",
                "`members` must be an array",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            write(&tmp.path().join("Cargo.toml"), manifest);
            let err = load_workspace(tmp.path()).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn slash_only_member_is_reported_as_empty() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"/\"]\n");

        let err = load_workspace(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("workspace member pattern is empty"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn glob_members_are_sorted_filtered_and_deduplicated() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\", \"crates/beta\"]\n",
        );
        write(&tmp.path().join("crates/beta/Cargo.toml"), "[package]\nname='b'\nversion='0.1.0'\n");
        write(
            &tmp.path().join("crates/alpha/Cargo.toml"),
            "[package]\nname='a'\nversion='0.1.0'\n",
        );
        write(&tmp.path().join("crates/file"), "not a directory");
        fs::create_dir_all(tmp.path().join("crates/no-manifest")).unwrap();

        let paths: Vec<_> = load_workspace(tmp.path())
            .unwrap()
            .members
            .into_iter()
            .map(|member| member.manifest_relpath)
            .collect();
        assert_eq!(paths, ["crates/alpha/Cargo.toml", "crates/beta/Cargo.toml"]);
    }

    #[test]
    fn non_utf8_member_name_is_returned_as_an_error() {
        #[cfg(unix)]
        let name = OsString::from_vec(vec![0xff]);
        #[cfg(windows)]
        let name = OsString::from_wide(&[0xd800]);

        let err = member_name(&name, Path::new("crates")).unwrap_err();
        assert_eq!(err.to_string(), "non-UTF-8 directory name in crates");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn manifest_without_workspace_or_package_errors() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(&root.join("Cargo.toml"), "# empty\n");
        let err = load_workspace(root).unwrap_err();
        assert!(err.to_string().contains("neither [workspace] nor [package]"));
    }

    #[test]
    fn normalize_relpath_uses_forward_slashes() {
        assert_eq!(normalize_relpath("../shared/Cargo.toml"), "../shared/Cargo.toml");
        assert_eq!(normalize_relpath("a/b/c"), "a/b/c");
        assert_eq!(normalize_relpath("a\\b\\c"), if cfg!(windows) { "a/b/c" } else { "a\\b\\c" });
        assert_eq!(normalize_relpath("./crates/example/Cargo.toml"), "crates/example/Cargo.toml");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn workspace_resolving_to_zero_members_errors() {
        // A `crates/*` glob whose parent dir doesn't exist resolves to zero
        // members; an empty workspace is rejected.
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"nonexistent/*\"]\n");
        let err = load_workspace(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("zero members"), "{err}");
    }

    #[test]
    fn repository_root_zero_member_error_names_the_repository_root() {
        for (root, description) in [("", "the repository root"), ("workspace", "workspace")] {
            let error = parse_workspace(Path::new(root), "[workspace]\n", |_| Ok(Vec::new())).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("workspace at {description} resolved to zero members")),
                "{error}"
            );
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn empty_member_pattern_errors() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"\"]\n");
        let err = load_workspace(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("pattern is empty"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn glob_with_existing_parent_but_no_member_dirs_resolves_empty() {
        // `crates/*` where `crates/` exists but contains no member dirs:
        // the glob expands to nothing (Cargo tolerates this), so the
        // workspace ends up with zero members and is rejected -- exercising
        // the is_dir() == true, no-entries path of expand_member_pattern.
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n");
        fs::create_dir_all(tmp.path().join("crates")).unwrap();
        let err = load_workspace(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("zero members"), "{err}");
    }

    #[test]
    fn glob_expansion_orders_directory_results_and_preserves_enumeration_failures() {
        let root = Path::new("workspace");
        let parent = root.join("crates");
        let mut members = Vec::new();
        expand_member_pattern_with(
            root,
            "crates/*",
            &mut members,
            |path| {
                assert_eq!(path, parent);
                true
            },
            |_| Ok(vec![parent.join("zeta"), parent.join("alpha")]),
        )
        .expect("synthetic directory entries are expanded");
        assert_eq!(
            members.iter().map(|member| member.manifest_relpath.as_str()).collect::<Vec<_>>(),
            ["crates/alpha/Cargo.toml", "crates/zeta/Cargo.toml"]
        );
        let error = expand_member_pattern_with(
            root,
            "crates/*",
            &mut Vec::new(),
            |_| true,
            |path| member_directory_entries(Err(std::io::Error::other("directory unavailable")), path),
        )
        .expect_err("directory enumeration errors propagate through expansion");
        assert_eq!(
            error.to_string().split(" (at ").next(),
            Some(format!("directory unavailable\n> failed to read directory {}", parent.display()).as_str())
        );
        expand_member_pattern_with(
            root,
            "crates/*",
            &mut Vec::new(),
            |_| false,
            |_| panic!("a missing parent must not be enumerated"),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn glob_expansion_propagates_non_utf8_directory_name_errors() {
        use std::os::unix::ffi::OsStringExt as _;
        let root = Path::new("workspace");
        let parent = root.join("crates");
        let invalid = parent.join(std::ffi::OsString::from_vec(vec![0xff]));
        let error = expand_member_pattern_with(root, "crates/*", &mut Vec::new(), |_| true, |_| Ok(vec![invalid]))
            .expect_err("invalid directory names return errors instead of panicking");
        assert!(error.to_string().contains("non-UTF-8 directory name"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn glob_expansion_returns_non_utf8_windows_directory_name_errors() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        let root = Path::new("workspace");
        let member = root.join("crates").join(OsString::from_wide(&[0xd800]));
        let mut members = Vec::new();
        let error = expand_member_pattern_with(root, "crates/*", &mut members, |_| true, |_| Ok(vec![member])).unwrap_err();
        assert!(error.to_string().contains("non-UTF-8 directory name"), "{error}");
        assert_eq!(members.len(), 0);
    }

    #[test]
    fn member_entry_errors_are_not_discarded() {
        let parent = Path::new("crates");
        let error =
            member_paths([Err(std::io::Error::other("entry unavailable"))], parent).expect_err("an unreadable entry must fail enumeration");
        let diagnostic = error.to_string();
        assert_eq!(
            diagnostic.split(" (at ").next(),
            Some("entry unavailable\n> failed to enumerate directory crates")
        );
    }
}
