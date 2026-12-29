// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `.anvil/manifest.toml` — the sidecar manifest.
//!
//! Tracks, for every owned file and every managed region, the checksum of
//! what `cargo-anvil` most recently rendered there. This is the single
//! source of truth for "what did the tool last write" — drift detection
//! compares this against the current on-disk content and the current
//! template content.
//!
//! Schema is documented in [`updates.md §1`](../../docs/design/updates.md).
//! The schema version is `2`. Newer schemas cause the tool to refuse
//! running; schema 1 is read without JSON scanner or selector provenance.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use ohno::{AppError, IntoAppError as _, app_err, bail};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};

/// Repository-relative path of the current manifest.
pub const MANIFEST_FILE_NAME: &str = ".anvil/manifest.toml";

/// Repository-relative path used before generated-file consolidation.
pub const LEGACY_MANIFEST_FILE_NAME: &str = ".anvil.lock";

/// Current schema version we read/write.
pub const SCHEMA_VERSION: i64 = 2;

/// The full parsed manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// The tool that last wrote this lock: its cargo-subcommand token
    /// (`anvil`, or a downstream tool's subcommand). This is the identity
    /// the single-tool guard keys on. `None` for empty/never-written
    /// manifests and for legacy locks written before the field split (which
    /// is treated as "no recorded tool" so the guard never fires).
    pub tool: Option<String>,

    /// The version of the binary that last wrote the lock. Informational.
    pub tool_version: Option<String>,

    /// A `sha256` over the whole catalog the writing build carried.
    /// Provenance and diagnostics only — never a gate.
    pub catalog_checksum: Option<String>,

    /// Last-rendered checksum per owned file, keyed by repo-root-relative
    /// forward-slash path.
    pub files: BTreeMap<String, String>,

    /// Deferred proposal state per owned file. The live generated checksum
    /// remains in [`Self::files`] until the proposal is accepted.
    pub deferred_files: BTreeMap<String, DeferredFile>,

    /// Last-rendered checksum per managed region, keyed by `(host_path,
    /// region_id)`.
    pub regions: BTreeMap<RegionKey, String>,

    /// JSON array selector recorded for regions created through the structural
    /// JSON array API. Ordinary slash-comment regions have no entry here.
    pub json_array_paths: BTreeMap<RegionKey, Vec<String>>,

    /// Hosts that must retain JSONC-aware marker scanning because they contain
    /// or previously contained structural JSON array ownership.
    pub json_scanner_hosts: BTreeSet<String>,
}

/// Composite key identifying one managed region.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegionKey {
    /// The host file's repo-root-relative forward-slash path.
    pub host: String,
    /// The region's stable `id` from the sentinel comments.
    pub id: String,
}

/// Persisted state for a compatibility-held owned-file proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredFile {
    /// Checksum of the proposed generated content.
    pub checksum: String,
    /// Whether this file is the customization that holds the coupled set.
    pub blocks_set: bool,
}

/// Reject a manifest path that would resolve outside the repository root, or
/// to the root itself.
///
/// Every path in the manifest is joined to the repository root and then read,
/// written or deleted. `Path::join` replaces the base entirely when given an
/// absolute path or a drive-qualified one, and `..` climbs out of it, so a
/// manifest that has been corrupted or hand-edited could direct those
/// operations at arbitrary locations. An empty or purely relative path
/// (`""`, `"."`) resolves to the repository root, so the same operations would
/// target a directory. Paths are always stored `/`-separated and
/// repository-relative, so anything else is malformed.
///
/// # Errors
///
/// Returns an error naming `context` and the offending path when it is
/// absolute, carries a drive or network-share prefix or a backslash, contains
/// a `..` component, or names no file at all.
pub(crate) fn ensure_contained(path: &str, context: &str) -> Result<(), AppError> {
    ensure_contained_with(path, context, contained_path_shape)
}

fn ensure_contained_with<'a>(
    path: &'a str,
    context: &str,
    shape: impl FnOnce(&'a str, &str) -> Result<(usize, &'a str), AppError>,
) -> Result<(), AppError> {
    // The format is `/`-separated, and the platforms disagree about `\`:
    // Windows treats it as a separator, Unix as an ordinary filename character.
    // A path carrying one therefore denotes different things on different
    // machines and slips past whichever check is written in terms of the other
    // -- `a\` counts a component on Windows yet ends no `/` segment, and
    // `..\x` climbs on Windows while reading as one filename on Unix. Rejected
    // rather than interpreted.
    //
    // A drive qualifier divides the platforms the same way: `Path::components`
    // reports `C:x.txt` as a `Prefix` on Windows and as one ordinary name on
    // Unix, so the check below cannot see it there. Matched lexically instead.
    let drive_qualified = {
        let mut chars = path.chars();
        matches!((chars.next(), chars.next()), (Some(letter), Some(':')) if letter.is_ascii_alphabetic())
    };
    if path.contains('\\') || drive_qualified {
        bail!("{context} '{path}' must be a relative path inside the repository");
    }
    let (names, last) = shape(path, context)?;
    // #[gamma::skip(expr.increment, reason = "A real component scan with zero names ends in an empty segment or dot, which independently rejects the path; increasing a positive component count cannot change whether a file is named.", tag = "equivalent")]
    if path_names_no_file(names, last) {
        bail!("{context} '{path}' must name a file inside the repository");
    }
    Ok(())
}

fn contained_path_shape<'a>(path: &'a str, context: &str) -> Result<(usize, &'a str), AppError> {
    let mut names = 0_usize;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) => names += 1,
            // `.` is not a directory entry, so `resolve_existing_case_insensitive`
            // cannot fold it away: `./Justfile` stays a second spelling of a live
            // path, and a liveness check that compares resolved strings misses it.
            // Rejected so one file has one key.
            Component::CurDir | Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                bail!("{context} '{path}' must be a relative path inside the repository");
            }
        }
    }
    let last = path.rsplit('/').next().unwrap_or_default();
    Ok((names, last))
}

fn path_names_no_file(names: usize, last: &str) -> bool {
    // `Path::components` folds a trailing `.` away, so `a/.` arrives as a lone
    // `Normal("a")` and satisfies the count above while naming a directory.
    // Paths are stored `/`-separated, so the raw final segment is what decides
    // whether a file is named at all.
    names == 0 || last.is_empty() || last == "."
}

impl Manifest {
    /// Path the manifest should be saved at, given a workspace root.
    #[must_use]
    pub fn path_for(repo_root: &Path) -> PathBuf {
        repo_root.join(MANIFEST_FILE_NAME)
    }

    /// Load the manifest from `repo_root`, returning an empty manifest if no
    /// file exists.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but can't be read, can't be
    /// parsed, or declares an unsupported schema version.
    #[cfg(any(test, feature = "test-util"))]
    pub fn load(repo_root: &Path) -> Result<Self, AppError> {
        let current_path = Self::path_for(repo_root);
        let legacy_path = repo_root.join(LEGACY_MANIFEST_FILE_NAME);
        let current = read_optional(&current_path)?;
        // #[gamma::skip(try.propagate_to_unwrap, reason = "This cfg(test/test-util) filesystem adapter is covered through from_sources and the production UpdateIo seam; distinguishing propagation from panic here requires a generated disk-failure fixture, which repository test policy prohibits.")]
        let legacy = read_optional(&legacy_path)?;
        Self::from_sources(
            current,
            legacy,
            &current_path.display().to_string(),
            &legacy_path.display().to_string(),
        )
    }

    pub(crate) fn from_sources(
        current: Option<String>,
        legacy: Option<String>,
        current_name: &str,
        legacy_name: &str,
    ) -> Result<Self, AppError> {
        let current = current
            .map(|text| Self::parse(&text).into_app_err_with(|| format!("failed to parse manifest at {current_name}")))
            .transpose()?;
        let legacy = legacy
            .map(|text| Self::parse(&text).into_app_err_with(|| format!("failed to parse manifest at {legacy_name}")))
            .transpose()?;
        match (current, legacy) {
            (None, None) => Ok(Self::default()),
            (Some(manifest), None) | (None, Some(manifest)) => Ok(manifest),
            (Some(current), Some(legacy)) if current == legacy => Ok(current),
            (Some(_), Some(_)) => bail!(
                "{current_name} and {legacy_name} contain different ownership state; remove the obsolete file after reconciling the manifests"
            ),
        }
    }

    /// Parse a manifest from a TOML string.
    ///
    /// # Errors
    ///
    /// Returns an error on malformed TOML or unsupported schema version.
    #[expect(clippy::too_many_lines, reason = "parses one compact versioned lock schema in declaration order")]
    pub fn parse(text: &str) -> Result<Self, AppError> {
        let doc: DocumentMut = text.parse::<DocumentMut>().into_app_err("manifest is not valid TOML")?;

        let version = doc
            .get("version")
            .and_then(Item::as_integer)
            .ok_or_else(|| app_err!("manifest is missing a top-level `version` integer"))?;
        if version > SCHEMA_VERSION {
            bail!("manifest schema version {version} is newer than supported ({SCHEMA_VERSION}); upgrade cargo-anvil");
        }

        let tool = doc.get("tool").and_then(Item::as_str).map(str::to_owned);
        // `tool_version` falls back to the version token of a legacy
        // `rendered_by` string ("cargo-anvil 0.1.0"). The `tool` guard field
        // deliberately does NOT fall back to `rendered_by`: a pre-split lock
        // has no recorded tool, so the guard must not fire on it.
        let tool_version = doc.get("tool_version").and_then(Item::as_str).map(str::to_owned).or_else(|| {
            doc.get("rendered_by")
                .and_then(Item::as_str)
                .and_then(|rb| rb.split_whitespace().last())
                .map(str::to_owned)
        });
        let catalog_checksum = doc.get("catalog_checksum").and_then(Item::as_str).map(str::to_owned);
        let mut json_scanner_hosts = BTreeSet::new();
        if version >= 2
            && let Some(hosts) = doc.get("json_scanner_hosts")
        {
            let hosts = hosts
                .as_array()
                .ok_or_else(|| app_err!("top-level `json_scanner_hosts` must be an array"))?;
            for host in hosts {
                let host = host
                    .as_str()
                    .ok_or_else(|| app_err!("top-level `json_scanner_hosts` has a non-string component"))?
                    .to_owned();
                ensure_contained(&host, "`json_scanner_hosts` entry")?;
                json_scanner_hosts.insert(host);
            }
        }

        let mut files = BTreeMap::new();
        if let Some(arr) = doc.get("file").and_then(Item::as_array_of_tables) {
            for table in arr {
                let path = table
                    .get("path")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[file]] entry is missing `path`"))?
                    .to_owned();
                let checksum = table
                    .get("checksum")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[file]] entry '{path}' is missing `checksum`"))?
                    .to_owned();
                if files.insert(path.clone(), checksum).is_some() {
                    bail!("duplicate [[file]] entry for '{path}'");
                }
                ensure_contained(&path, "[[file]] entry")?;
            }
        }

        let mut deferred_files = BTreeMap::new();
        if let Some(arr) = doc.get("deferred_file").and_then(Item::as_array_of_tables) {
            for table in arr {
                let path = table
                    .get("path")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[deferred_file]] entry is missing `path`"))?
                    .to_owned();
                let checksum = table
                    .get("checksum")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[deferred_file]] entry '{path}' is missing `checksum`"))?
                    .to_owned();
                let blocks_set = table.get("blocks_set").and_then(Item::as_bool).unwrap_or(true);
                if deferred_files.insert(path.clone(), DeferredFile { checksum, blocks_set }).is_some() {
                    bail!("duplicate [[deferred_file]] entry for '{path}'");
                }
                ensure_contained(&path, "[[deferred_file]] entry")?;
            }
        }

        let mut regions = BTreeMap::new();
        let mut json_array_paths = BTreeMap::new();
        if let Some(arr) = doc.get("region").and_then(Item::as_array_of_tables) {
            for table in arr {
                let host = table
                    .get("host")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[region]] entry is missing `host`"))?
                    .to_owned();
                let id = table
                    .get("id")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[region]] entry '{host}' is missing `id`"))?
                    .to_owned();
                let checksum = table
                    .get("checksum")
                    .and_then(Item::as_str)
                    .ok_or_else(|| app_err!("[[region]] entry '{host}'/'{id}' is missing `checksum`"))?
                    .to_owned();
                let key = RegionKey { host, id };
                if regions.insert(key.clone(), checksum).is_some() {
                    bail!("duplicate [[region]] entry for host '{}' id '{}'", key.host, key.id);
                }
                if version >= 2
                    && let Some(path) = table.get("json_array_path")
                {
                    if !crate::emit::json_array_region::is_json_host(&key.host) {
                        bail!(
                            "[[region]] entry '{}'/'{}' has `json_array_path` but its host does not have a .json suffix",
                            key.host,
                            key.id
                        );
                    }
                    let path = path
                        .as_array()
                        .ok_or_else(|| app_err!("[[region]] entry '{}'/'{}' has a non-array `json_array_path`", key.host, key.id))?;
                    let path = path
                        .iter()
                        .map(|component| {
                            component.as_str().map(str::to_owned).ok_or_else(|| {
                                app_err!(
                                    "[[region]] entry '{}'/'{}' has a non-string `json_array_path` component",
                                    key.host,
                                    key.id
                                )
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if path.is_empty() {
                        bail!("[[region]] entry '{}'/'{}' has an empty `json_array_path`", key.host, key.id);
                    }
                    json_array_paths.insert(key.clone(), path);
                }
                ensure_contained(&key.host, "[[region]] host")?;
            }
        }

        Ok(Self {
            tool,
            tool_version,
            catalog_checksum,
            files,
            deferred_files,
            regions,
            json_array_paths,
            json_scanner_hosts,
        })
    }

    /// Render the manifest as a deterministic TOML string.
    ///
    /// Entries are sorted (files alphabetically by path; regions by
    /// `(host, id)`). The output ends with a trailing newline.
    #[must_use]
    pub fn to_toml(&self) -> String {
        let mut doc = DocumentMut::new();

        doc.insert("version", value(SCHEMA_VERSION));
        if let Some(tool) = &self.tool {
            doc.insert("tool", value(tool.as_str()));
        }
        if let Some(tool_version) = &self.tool_version {
            doc.insert("tool_version", value(tool_version.as_str()));
        }
        if let Some(catalog_checksum) = &self.catalog_checksum {
            doc.insert("catalog_checksum", value(catalog_checksum.as_str()));
        }
        if !self.json_scanner_hosts.is_empty() {
            let mut hosts = Array::new();
            for host in &self.json_scanner_hosts {
                hosts.push(host.as_str());
            }
            doc.insert("json_scanner_hosts", Item::Value(hosts.into()));
        }

        let mut file_tables = ArrayOfTables::new();
        for (path, checksum) in &self.files {
            let mut table = Table::new();
            table.insert("path", value(path.as_str()));
            table.insert("checksum", value(checksum.as_str()));
            file_tables.push(table);
        }
        doc.insert("file", Item::ArrayOfTables(file_tables));

        // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "toml_edit serializes an empty array-of-tables as no output, so inserting it for an empty map produces the same manifest text")]
        if !self.deferred_files.is_empty() {
            let mut deferred_file_tables = ArrayOfTables::new();
            for (path, deferred) in &self.deferred_files {
                let mut table = Table::new();
                table.insert("path", value(path.as_str()));
                table.insert("checksum", value(deferred.checksum.as_str()));
                table.insert("blocks_set", value(deferred.blocks_set));
                deferred_file_tables.push(table);
            }
            doc.insert("deferred_file", Item::ArrayOfTables(deferred_file_tables));
        }

        let mut region_tables = ArrayOfTables::new();
        for (key, checksum) in &self.regions {
            let mut table = Table::new();
            table.insert("host", value(key.host.as_str()));
            table.insert("id", value(key.id.as_str()));
            table.insert("checksum", value(checksum.as_str()));
            if let Some(path) = self.json_array_paths.get(key) {
                let mut array = Array::new();
                for component in path {
                    array.push(component.as_str());
                }
                table.insert("json_array_path", Item::Value(array.into()));
            }
            region_tables.push(table);
        }
        doc.insert("region", Item::ArrayOfTables(region_tables));

        // Normalize to exactly one trailing newline regardless of how
        // toml_edit serialized the document — `trim_end_matches` collapses
        // zero-or-more trailing newlines so there is no conditional branch
        // to leave uncovered.
        let body = doc.to_string();
        let trimmed = body.trim_end_matches('\n');
        let mut out = String::with_capacity(trimmed.len() + 1);
        out.push_str(trimmed);
        out.push('\n');
        out
    }

    /// Save the manifest to `<repo_root>/.anvil/manifest.toml` atomically (write
    /// to a temp file, then rename).
    ///
    /// # Errors
    ///
    /// Returns an error if the write fails.
    #[cfg(any(test, feature = "test-util"))]
    pub fn save(&self, repo_root: &Path) -> Result<(), AppError> {
        save_text(repo_root, &self.to_toml())
    }

    /// Insert or update one file entry.
    #[cfg(any(test, feature = "test-util"))]
    pub fn set_file(&mut self, path: impl Into<String>, checksum: impl Into<String>) {
        self.files.insert(path.into(), checksum.into());
    }

    /// Insert or update one region entry.
    #[cfg(any(test, feature = "test-util"))]
    pub fn set_region(&mut self, host: impl Into<String>, id: impl Into<String>, checksum: impl Into<String>) {
        self.regions.insert(
            RegionKey {
                host: host.into(),
                id: id.into(),
            },
            checksum.into(),
        );
    }

    /// The checksum recorded for an owned file, tolerating a case-only
    /// difference between the lock and the path the caller resolved from disk.
    ///
    /// Plan items carry the host's real on-disk casing; a lock entry carries
    /// whatever casing it had when it was written. Comparing the two exactly
    /// makes a case-only rename look like a file anvil has never seen, which
    /// costs the file its provenance: it is planned as repository-authored and
    /// earns a spurious proposal, and the removal pass retires the very entry
    /// that names it.
    pub fn file_checksum(&self, path: &str) -> Option<&str> {
        self.files.get(path).map(String::as_str).or_else(|| {
            self.files
                .iter()
                .find(|(key, _)| key.as_str().eq_ignore_ascii_case(path))
                .map(|(_, checksum)| checksum.as_str())
        })
    }

    /// The proposed checksum recorded for a deferred owned file, tolerating a
    /// case-only path difference.
    pub(crate) fn deferred_file(&self, path: &str) -> Option<&DeferredFile> {
        self.deferred_files.get(path).or_else(|| {
            self.deferred_files
                .iter()
                .find(|(key, _)| key.as_str().eq_ignore_ascii_case(path))
                .map(|(_, state)| state)
        })
    }

    /// Whether the lock records any managed region hosted by `path`, comparing
    /// the host without case for the reason [`Self::file_checksum`] gives.
    ///
    /// This is the provenance that separates "a file anvil composes, whose
    /// regions have been removed" from "a file anvil has never owned". The two
    /// have opposite recoveries, so the distinction decides which one a refusal
    /// tells the reader to reach for.
    #[must_use]
    pub fn has_region_host(&self, path: &str) -> bool {
        self.regions.keys().any(|key| key.host.as_str().eq_ignore_ascii_case(path))
    }

    /// The checksum recorded for one managed region, tolerating a case-only
    /// difference in the host for the reason [`Self::file_checksum`] gives.
    ///
    /// The id is matched exactly: ids come from the catalog, not from disk, so
    /// two that differ only in case are two different regions. Only the host
    /// travels through the filesystem and can come back respelled.
    #[must_use]
    pub fn region_checksum(&self, host: &str, id: &str) -> Option<&str> {
        let key = RegionKey {
            host: host.to_owned(),
            id: id.to_owned(),
        };
        self.regions.get(&key).map(String::as_str).or_else(|| {
            let mut matches = self
                .regions
                .iter()
                .filter(|(key, _)| key.id == id && key.host.as_str().eq_ignore_ascii_case(host))
                .map(|(_, checksum)| checksum.as_str());
            let checksum = matches.next()?;
            matches.next().is_none().then_some(checksum)
        })
    }
}

pub(crate) fn save_text(repo_root: &Path, text: &str) -> Result<(), AppError> {
    save_text_with_write(repo_root, text, |path, bytes| std::fs::write(path, bytes))
}

fn save_text_with_write(repo_root: &Path, text: &str, write: impl FnOnce(&Path, &[u8]) -> std::io::Result<()>) -> Result<(), AppError> {
    let path = Manifest::path_for(repo_root);
    let parent = path
        .parent()
        .expect("Manifest::path_for appends .anvil/manifest.toml, which always has a parent");
    // #[gamma::skip(try.propagate_to_unwrap, reason = "This cfg(test/test-util) filesystem adapter delegates to create_dir_all; distinguishing propagation from panic requires a generated disk-failure fixture, which repository test policy prohibits.")]
    std::fs::create_dir_all(parent).into_app_err_with(|| format!("failed to create manifest directory {}", parent.display()))?;
    let tmp = path.with_extension("toml.tmp");
    // Clear the staging name before writing so a stale symlink cannot redirect
    // the write outside the repository.
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        // #[gamma::skip(match_guard.always_true, reason = "This cfg(test/test-util) staging-file adapter would require a generated permission-denied filesystem fixture to distinguish this guard, which repository test policy prohibits.")]
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).into_app_err_with(|| format!("failed to clear the temporary file {}", tmp.display()));
        }
    }
    write(&tmp, text.as_bytes()).into_app_err_with(|| format!("failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).into_app_err_with(|| format!("failed to rename {} -> {}", tmp.display(), path.display()))?;
    retire_legacy_manifest(&repo_root.join(LEGACY_MANIFEST_FILE_NAME), |path| std::fs::remove_file(path))
}

fn retire_legacy_manifest(legacy: &Path, remove: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<(), AppError> {
    match remove(legacy) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).into_app_err_with(|| format!("failed to retire legacy manifest {}", legacy.display()));
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "test-util"))]
fn read_optional(path: &Path) -> Result<Option<String>, AppError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).into_app_err_with(|| format!("failed to read {}", path.display())),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn legacy_manifest_retirement_preserves_removal_failures() {
        let legacy = Path::new(LEGACY_MANIFEST_FILE_NAME);
        for result in [Ok(()), Err(std::io::Error::from(std::io::ErrorKind::NotFound))] {
            retire_legacy_manifest(legacy, |requested| {
                assert_eq!(requested, legacy);
                result
            })
            .unwrap();
        }

        let error = retire_legacy_manifest(legacy, |requested| {
            assert_eq!(requested, legacy);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "scripted removal refusal",
            ))
        })
        .unwrap_err();
        let cause = error.find_source::<std::io::Error>().unwrap();
        assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(cause.to_string(), "scripted removal refusal");
        let display = error.to_string();
        let (context, _) = display.lines().nth(1).unwrap().split_once(" (at ").unwrap();
        assert_eq!(context, "> failed to retire legacy manifest .anvil.lock");
    }

    #[test]
    fn scanner_host_paths_reject_escapes_with_the_field_context() {
        let error = super::Manifest::parse("version = 2\njson_scanner_hosts = ['../outside.json']\n").unwrap_err();
        assert_eq!(
            error.to_string(),
            "`json_scanner_hosts` entry '../outside.json' must be a relative path inside the repository"
        );
    }

    #[test]
    fn survivor_drive_qualified_paths_are_rejected_before_platform_component_classification() {
        for path in ["C:file", "z:nested/file"] {
            let calls = std::cell::Cell::new(0);
            let error = ensure_contained_with(path, "portable", |path, _| {
                calls.set(calls.get() + 1);
                Ok((path.split('/').count(), path.rsplit('/').next().unwrap()))
            })
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("portable '{path}' must be a relative path inside the repository")
            );
            assert_eq!(calls.get(), 0);
        }
        let calls = std::cell::Cell::new(0);
        ensure_contained_with("folder/file", "portable", |path, _| {
            calls.set(calls.get() + 1);
            Ok((2, path.rsplit('/').next().unwrap()))
        })
        .unwrap();
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn drive_qualified_paths_are_rejected_independently_of_backslashes() {
        for path in ["C:file", "z:nested/file"] {
            let error = ensure_contained(path, "campaign").expect_err("drive-qualified paths must be rejected");
            assert_eq!(
                error.to_string(),
                format!("campaign '{path}' must be a relative path inside the repository")
            );
        }
    }

    #[test]
    fn region_checksum_never_matches_an_unrelated_case_folded_host() {
        let mut manifest = Manifest::default();
        manifest.set_region("other.toml", "same-id", "other");
        assert_eq!(manifest.region_checksum("Cargo.toml", "same-id"), None);
    }

    #[test]
    fn manifest_source_errors_name_the_failing_source() {
        for (current, legacy, expected) in [
            (Some("not = [valid".to_owned()), None, "current.toml"),
            (None, Some("not = [valid".to_owned()), "legacy.lock"),
        ] {
            let error = Manifest::from_sources(current, legacy, "current.toml", "legacy.lock").unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn divergent_manifest_sources_are_refused() {
        let current = sample_manifest().to_toml();
        let mut legacy = sample_manifest();
        legacy.set_file("extra.txt", "sha256:extra");

        let error = Manifest::from_sources(Some(current), Some(legacy.to_toml()), "current.toml", "legacy.lock").unwrap_err();
        assert!(error.to_string().contains("contain different ownership state"), "{error}");
    }

    fn sample_manifest() -> Manifest {
        let mut m = Manifest {
            tool: Some("anvil".into()),
            tool_version: Some("0.1.0".into()),
            catalog_checksum: Some("sha256:abcd".into()),
            ..Manifest::default()
        };
        m.set_file("Justfile", "sha256:aaaa");
        m.set_file("justfiles/anvil/checks/fmt.just", "sha256:bbbb");
        m.deferred_files.insert(
            "justfiles/anvil/groups.just".to_owned(),
            DeferredFile {
                checksum: "sha256:pending".to_owned(),
                blocks_set: true,
            },
        );
        m.set_region("Cargo.toml", "anvil-workspace-lints", "sha256:cccc");
        m.set_region("Justfile", "anvil-imports", "sha256:dddd");
        m.json_array_paths.insert(
            RegionKey {
                host: "CloudBuild.json".to_owned(),
                id: "anvil-source-root".to_owned(),
            },
            vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
        );
        m.json_scanner_hosts.insert("CloudBuild.json".to_owned());
        m.set_region("CloudBuild.json", "anvil-source-root", "sha256:eeee");
        m
    }

    #[test]
    fn round_trip_preserves_content() {
        let m1 = sample_manifest();
        let text = m1.to_toml();
        let m2 = Manifest::parse(&text).unwrap();
        assert_eq!(m1, m2);
    }

    #[test]
    fn deferred_files_validate_paths_and_required_fields() {
        for (text, expected) in [
            (
                "version = 2\n[[deferred_file]]\npath = \"../outside\"\nchecksum = \"sha256:x\"\n",
                "[[deferred_file]] entry '../outside' must be a relative path inside the repository",
            ),
            ("version = 2\n[[deferred_file]]\nchecksum = \"sha256:x\"\n", "is missing `path`"),
            ("version = 2\n[[deferred_file]]\npath = \"inside\"\n", "is missing `checksum`"),
        ] {
            let error = Manifest::parse(text).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn duplicate_deferred_files_are_rejected() {
        let error = Manifest::parse(
            "version = 2\n\
             [[deferred_file]]\npath = \"inside\"\nchecksum = \"sha256:a\"\n\
             [[deferred_file]]\npath = \"inside\"\nchecksum = \"sha256:b\"\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("duplicate [[deferred_file]] entry"), "{error}");
    }

    #[test]
    fn deferred_files_without_a_role_default_to_blocking() {
        let manifest = Manifest::parse(
            "version = 2\n\
             [[deferred_file]]\npath = \"inside\"\nchecksum = \"sha256:a\"\n",
        )
        .unwrap();
        assert!(manifest.deferred_files["inside"].blocks_set);
    }

    #[test]
    fn empty_manifest_round_trip() {
        let m1 = Manifest::default();
        let text = m1.to_toml();
        assert_eq!(text, "version = 2\n");
        let m2 = Manifest::parse(&text).unwrap();
        assert_eq!(m1, m2);
    }

    #[test]
    fn to_toml_always_ends_with_exactly_one_newline() {
        // Catches mutation of the `if !out.ends_with('\n')` guard in to_toml.
        // Asserting `ends_with('\n')` alone is insufficient: when toml_edit's
        // serialization naturally ends with '\n' (the common case), the
        // mutated guard would double the newline -- still ending with '\n',
        // so a weaker assertion would pass.
        for m in [Manifest::default(), sample_manifest()] {
            let text = m.to_toml();
            let stripped = text.trim_end_matches('\n');
            assert_eq!(
                format!("{stripped}\n"),
                text,
                "to_toml output must end with exactly one newline, got: {text:?}"
            );
            assert_eq!(
                text.capacity(),
                text.len(),
                "to_toml allocates exactly enough room for its normalized trailing newline"
            );
        }
    }

    #[test]
    fn toml_output_is_deterministic() {
        // Same content via two different insertion orders should serialize identically.
        let mut a = Manifest::default();
        a.set_file("z", "sha256:1");
        a.set_file("a", "sha256:2");
        let mut b = Manifest::default();
        b.set_file("a", "sha256:2");
        b.set_file("z", "sha256:1");
        assert_eq!(a.to_toml(), b.to_toml());
    }

    #[test]
    fn rejects_newer_schema() {
        let text = "version = 999\n";
        let err = Manifest::parse(text).unwrap_err();
        assert!(err.to_string().contains("newer than supported"));
    }

    #[test]
    fn provenance_fields_round_trip() {
        let m = sample_manifest();
        let parsed = Manifest::parse(&m.to_toml()).unwrap();
        assert_eq!(parsed.tool.as_deref(), Some("anvil"));
        assert_eq!(parsed.tool_version.as_deref(), Some("0.1.0"));
        assert_eq!(parsed.catalog_checksum.as_deref(), Some("sha256:abcd"));
    }

    #[test]
    fn legacy_rendered_by_parses_without_setting_tool() {
        // A pre-split lock has only `rendered_by`. `tool` must stay None so
        // the single-tool guard never fires on it; `tool_version` is
        // recovered from the version token for display.
        let text = "version = 1\nrendered_by = \"cargo-anvil 0.3.1\"\n";
        let m = Manifest::parse(text).unwrap();
        assert_eq!(m.tool, None, "legacy lock must have no recorded tool");
        assert_eq!(m.tool_version.as_deref(), Some("0.3.1"));
        assert_eq!(m.catalog_checksum, None);
    }

    #[test]
    fn provenance_keys_serialize_after_version() {
        let text = sample_manifest().to_toml();
        let version_pos = text.find("version =").unwrap();
        let tool_pos = text.find("tool =").unwrap();
        let file_pos = text.find("[[file]]").unwrap();
        assert!(
            version_pos < tool_pos && tool_pos < file_pos,
            "provenance keys must sit between version and [[file]]:\n{text}"
        );
    }

    #[test]
    fn rejects_missing_version() {
        let text = "rendered_by = \"x\"\n";
        let err = Manifest::parse(text).unwrap_err();
        assert!(err.to_string().contains("`version`"));
    }

    #[test]
    fn malformed_toml_reports_the_parse_context() {
        let err = Manifest::parse("not = [valid").unwrap_err();
        assert!(err.to_string().contains("manifest is not valid TOML"), "{err}");
    }

    #[test]
    fn rejects_malformed_file_entry() {
        for (text, expected) in [
            (
                "version = 1\n[[file]]\nchecksum = \"sha256:x\"\n",
                "[[file]] entry is missing `path`",
            ),
            (
                "version = 1\n[[file]]\npath = \"foo\"\n",
                "[[file]] entry 'foo' is missing `checksum`",
            ),
        ] {
            let err = Manifest::parse(text).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn rejects_malformed_region_entry() {
        for (text, expected) in [
            (
                "version = 1\n[[region]]\nid = \"anvil-x\"\nchecksum = \"sha256:x\"\n",
                "[[region]] entry is missing `host`",
            ),
            (
                "version = 1\n[[region]]\nhost = \"Cargo.toml\"\nchecksum = \"sha256:x\"\n",
                "[[region]] entry 'Cargo.toml' is missing `id`",
            ),
            (
                "version = 1\n[[region]]\nhost = \"Cargo.toml\"\nid = \"anvil-x\"\n",
                "[[region]] entry 'Cargo.toml'/'anvil-x' is missing `checksum`",
            ),
            (
                "version = 2\n[[region]]\nhost = \"config.json\"\nid = \"entries\"\nchecksum = \"sha256:x\"\njson_array_path = \"entries\"\n",
                "[[region]] entry 'config.json'/'entries' has a non-array `json_array_path`",
            ),
            (
                "version = 2\n[[region]]\nhost = \"config.json\"\nid = \"entries\"\nchecksum = \"sha256:x\"\njson_array_path = []\n",
                "[[region]] entry 'config.json'/'entries' has an empty `json_array_path`",
            ),
            (
                "version = 2\n[[region]]\nhost = \"config.json\"\nid = \"entries\"\nchecksum = \"sha256:x\"\njson_array_path = [\"root\", 1]\n",
                "[[region]] entry 'config.json'/'entries' has a non-string `json_array_path` component",
            ),
            (
                "version = 2\n[[region]]\nhost = \"config.toml\"\nid = \"entries\"\nchecksum = \"sha256:x\"\njson_array_path = [\"entries\"]\n",
                "[[region]] entry 'config.toml'/'entries' has `json_array_path` but its host does not have a .json suffix",
            ),
        ] {
            let err = Manifest::parse(text).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn schema_one_ignores_json_provenance_fields() {
        let manifest = Manifest::parse(concat!(
            "version = 1\n",
            "json_scanner_hosts = [\"config.json\"]\n",
            "[[region]]\n",
            "host = \"config.json\"\n",
            "id = \"entries\"\n",
            "checksum = \"sha256:x\"\n",
            "json_array_path = [\"entries\"]\n",
        ))
        .unwrap();

        assert!(manifest.json_array_paths.is_empty());
        assert!(manifest.json_scanner_hosts.is_empty());
    }

    #[test]
    fn schema_one_rewrites_as_schema_two_without_losing_ownership() {
        let manifest = Manifest::parse(concat!(
            "version = 1\n",
            "[[file]]\n",
            "path = \"generated.txt\"\n",
            "checksum = \"sha256:file\"\n",
            "[[region]]\n",
            "host = \"config.json\"\n",
            "id = \"settings\"\n",
            "checksum = \"sha256:region\"\n",
        ))
        .unwrap();

        let rewritten = manifest.to_toml();
        let reparsed = Manifest::parse(&rewritten).unwrap();

        assert!(rewritten.starts_with("version = 2\n"));
        assert_eq!(reparsed.file_checksum("generated.txt"), Some("sha256:file"));
        assert_eq!(reparsed.region_checksum("config.json", "settings"), Some("sha256:region"));
    }

    #[test]
    fn rejects_malformed_json_scanner_hosts() {
        for (text, expected) in [
            (
                "version = 2\njson_scanner_hosts = \"config.json\"\n",
                "top-level `json_scanner_hosts` must be an array",
            ),
            (
                "version = 2\njson_scanner_hosts = [\"config.json\", 1]\n",
                "top-level `json_scanner_hosts` has a non-string component",
            ),
        ] {
            let error = Manifest::parse(text).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn rejects_duplicate_file_entry() {
        let text = "version = 1\n[[file]]\npath=\"x\"\nchecksum=\"sha256:1\"\n[[file]]\npath=\"x\"\nchecksum=\"sha256:2\"\n";
        let err = Manifest::parse(text).unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn rejects_duplicate_region_entry() {
        let text = "version = 1\n\
            [[region]]\nhost=\"Justfile\"\nid=\"anvil-x\"\nchecksum=\"sha256:1\"\n\
            [[region]]\nhost=\"Justfile\"\nid=\"anvil-x\"\nchecksum=\"sha256:2\"\n";
        let err = Manifest::parse(text).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn load_missing_file_yields_empty_manifest() {
        let tmp = TempDir::new().unwrap();
        let m = Manifest::load(tmp.path()).unwrap();
        assert_eq!(m, Manifest::default());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn load_invalid_utf8_returns_an_error_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(".anvil")).unwrap();
        std::fs::write(Manifest::path_for(tmp.path()), [0xff]).unwrap();
        Manifest::load(tmp.path()).unwrap_err();
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn save_clears_a_stale_temporary_sibling() {
        // The temporary file is anvil's own name, so an existing one is
        // replaced rather than written through -- otherwise a symlink left at
        // that path would redirect the write outside the repository.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(".anvil")).unwrap();
        let sibling = Manifest::path_for(tmp.path()).with_extension("toml.tmp");
        std::fs::write(&sibling, b"stale").unwrap();
        sample_manifest().save(tmp.path()).unwrap();
        assert!(!sibling.exists(), "the temporary sibling must not survive the rename");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn save_stops_when_the_temporary_sibling_cannot_be_cleared() {
        // Only a missing temporary file is absorbed. A directory occupies the
        // name here because `remove_file` refuses one on every platform,
        // without needing a permission the test may not have.
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(".anvil")).unwrap();
        let sibling = Manifest::path_for(tmp.path()).with_extension("toml.tmp");
        std::fs::create_dir(&sibling).unwrap();
        let err = sample_manifest().save(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("failed to clear"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn save_write_and_rename_failures_return_errors_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(".anvil")).unwrap();
        std::fs::create_dir(Manifest::path_for(tmp.path())).unwrap();
        assert!(sample_manifest().save(tmp.path()).is_err());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn save_staging_write_failure_returns_context_without_publishing_a_manifest() {
        let directory = TempDir::new().unwrap();
        let manifest = Manifest::path_for(directory.path());
        let error = save_text_with_write(directory.path(), "manifest contents", |path, bytes| {
            assert_eq!(path, manifest.with_extension("toml.tmp"));
            assert_eq!(bytes, b"manifest contents");
            Err(std::io::Error::other("staging write rejected"))
        })
        .unwrap_err();

        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains(&format!("failed to write {}", manifest.with_extension("toml.tmp").display())),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("staging write rejected"), "{diagnostic}");
        let cause = error
            .downcast_ref::<std::io::Error>()
            .expect("staging write failure retains its typed I/O cause");
        assert_eq!(cause.kind(), std::io::ErrorKind::Other);
        assert_eq!(cause.to_string(), "staging write rejected");
        assert!(!manifest.exists());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn save_then_load_round_trip() {
        let tmp = TempDir::new().unwrap();
        let m1 = sample_manifest();
        m1.save(tmp.path()).unwrap();
        assert!(Manifest::path_for(tmp.path()).is_file());

        let m2 = Manifest::load(tmp.path()).unwrap();
        assert_eq!(m1, m2);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn save_overwrites_existing() {
        let tmp = TempDir::new().unwrap();
        let m1 = sample_manifest();
        m1.save(tmp.path()).unwrap();

        let mut m2 = Manifest::default();
        m2.set_file("only", "sha256:e");
        m2.save(tmp.path()).unwrap();

        let loaded = Manifest::load(tmp.path()).unwrap();
        assert_eq!(loaded, m2);
        assert_eq!(loaded.files.len(), 1);
        assert!(loaded.regions.is_empty());
    }

    #[test]
    fn toml_ends_with_newline() {
        let text = sample_manifest().to_toml();
        assert!(text.ends_with('\n'));
    }

    /// The lock keeps whatever casing a path had when it was written, while a
    /// plan item carries the casing resolved from disk. An exact-only lookup
    /// loses the provenance of anvil's own file on a case-only rename, which
    /// is what makes the removal pass delete it.
    #[test]
    fn file_checksum_tolerates_a_case_only_difference() {
        let mut manifest = Manifest::default();
        manifest.set_file("justfiles/anvil/tools.just", "sha256:body");

        assert_eq!(manifest.file_checksum("justfiles/anvil/tools.just"), Some("sha256:body"));
        assert_eq!(manifest.file_checksum("justfiles/anvil/Tools.just"), Some("sha256:body"));
        assert_eq!(manifest.file_checksum("justfiles/anvil/other.just"), None);
    }

    /// An exact match must win over a case-insensitive one, so a repository
    /// holding two entries differing only in case still reads its own.
    #[test]
    fn file_checksum_prefers_the_exact_entry() {
        let mut manifest = Manifest::default();
        manifest.set_file("a/Thing.just", "sha256:upper");
        manifest.set_file("a/thing.just", "sha256:lower");

        assert_eq!(manifest.file_checksum("a/Thing.just"), Some("sha256:upper"));
        assert_eq!(manifest.file_checksum("a/thing.just"), Some("sha256:lower"));
    }

    /// The provenance that separates "a composed file whose regions were
    /// removed" from "a file anvil has never owned". The two have opposite
    /// recoveries, so a missed match sends the reader to delete a file anvil
    /// rendered.
    #[test]
    fn has_region_host_matches_without_case() {
        let mut manifest = Manifest::default();
        manifest.set_region(".anvil/container/Dockerfile", "anvil-container-base", "sha256:body");

        assert!(manifest.has_region_host(".anvil/container/Dockerfile"));
        assert!(manifest.has_region_host(".anvil/container/dockerfile"));
        assert!(!manifest.has_region_host(".anvil/container/Other"));
        assert!(!Manifest::default().has_region_host(".anvil/container/Dockerfile"));
    }
    /// The region counterpart of [`Manifest::file_checksum`]'s tolerance. The
    /// host travels through the filesystem and can come back respelled; the id
    /// comes from the catalog and never does, so two ids differing only in case
    /// stay two different regions.
    #[test]
    fn region_checksum_tolerates_a_case_only_host_difference() {
        let mut manifest = Manifest::default();
        manifest.set_region("Deny.toml", "anvil-deny-licenses", "sha256:body");

        assert_eq!(manifest.region_checksum("Deny.toml", "anvil-deny-licenses"), Some("sha256:body"));
        assert_eq!(manifest.region_checksum("deny.toml", "anvil-deny-licenses"), Some("sha256:body"));
        assert_eq!(manifest.region_checksum("deny.toml", "anvil-deny-bans"), None);
        assert_eq!(manifest.region_checksum("deny.toml", "ANVIL-DENY-LICENSES"), None);
    }

    /// An exact match must win over a case-insensitive one, so a repository
    /// holding two hosts differing only in case still reads its own.
    #[test]
    fn region_checksum_prefers_the_exact_host() {
        let mut manifest = Manifest::default();
        manifest.set_region("Deny.toml", "anvil-deny-licenses", "sha256:upper");
        manifest.set_region("deny.toml", "anvil-deny-licenses", "sha256:lower");

        assert_eq!(manifest.region_checksum("Deny.toml", "anvil-deny-licenses"), Some("sha256:upper"));
        assert_eq!(manifest.region_checksum("deny.toml", "anvil-deny-licenses"), Some("sha256:lower"));
        assert_eq!(manifest.region_checksum("other.toml", "anvil-deny-licenses"), None);
    }

    /// Without an exact key, two folded matches provide no stable provenance.
    #[test]
    fn region_checksum_rejects_an_ambiguous_case_insensitive_host() {
        let mut manifest = Manifest::default();
        manifest.set_region("Deny.toml", "anvil-deny-licenses", "sha256:upper");
        manifest.set_region("DENY.toml", "anvil-deny-licenses", "sha256:louder");

        assert_eq!(manifest.region_checksum("deny.toml", "anvil-deny-licenses"), None);
    }

    #[test]
    fn rejects_a_file_path_that_escapes_the_repository() {
        for escape in [
            "../outside.txt",
            "/etc/passwd",
            "a/../../b.txt",
            "a\\",
            "..\\outside.txt",
            "C:\\x.txt",
            "C:x.txt",
            "z:dir/file.txt",
            // `.` is a second spelling of a live path that resolution cannot
            // fold away, so it is rejected rather than accepted as an alias.
            ".",
            "./",
            "./Justfile",
        ] {
            // A TOML basic string treats `\` as an escape, so a path carrying
            // one has to arrive doubled or the document itself is malformed and
            // the parse fails before the path is ever validated.
            let literal = escape.replace('\\', "\\\\");
            let toml = format!("version = 1\ntool = \"anvil\"\n\n[[file]]\npath = \"{literal}\"\nchecksum = \"sha256:x\"\n");
            let err = Manifest::parse(&toml).unwrap_err();
            assert!(
                format!("{err}").contains("must be a relative path inside the repository"),
                "unexpected error for '{escape}': {err}"
            );
        }
    }

    #[test]
    fn file_path_errors_retain_the_file_entry_context() {
        let toml = "version = 1\ntool = \"anvil\"\n\n[[file]]\npath = \"../outside.txt\"\nchecksum = \"sha256:x\"\n";
        let err = Manifest::parse(toml).unwrap_err();
        assert_eq!(
            err.to_string(),
            "[[file]] entry '../outside.txt' must be a relative path inside the repository"
        );
    }

    #[test]
    fn rejects_a_region_host_that_escapes_the_repository() {
        let toml = "version = 1\ntool = \"anvil\"\n\n[[region]]\nhost = \"../Justfile\"\nid = \"anvil-imports\"\nchecksum = \"sha256:x\"\n";
        let err = Manifest::parse(toml).unwrap_err();
        assert_eq!(
            err.to_string(),
            "[[region]] host '../Justfile' must be a relative path inside the repository"
        );
    }

    #[test]
    fn contained_path_shape_counts_normal_components_from_zero() {
        assert_eq!(contained_path_shape("", "test").unwrap(), (0, ""));
        assert_eq!(contained_path_shape("file", "test").unwrap(), (1, "file"));
    }

    #[test]
    fn zero_normal_components_independently_means_no_file() {
        assert!(path_names_no_file(0, "synthetic-nonempty-segment"));
        assert!(!path_names_no_file(1, "file"));
    }

    #[test]
    fn rejects_a_path_that_names_no_file() {
        // `a/.` reaches here rather than the escape test: `Path::components`
        // folds a trailing `.` away, so the component loop never sees it and the
        // final-segment check is what catches it.
        for empty in ["", "a/", "a/."] {
            let toml = format!("version = 1\ntool = \"anvil\"\n\n[[file]]\npath = \"{empty}\"\nchecksum = \"sha256:x\"\n");
            let err = Manifest::parse(&toml).unwrap_err();
            assert!(
                format!("{err}").contains("must name a file inside the repository"),
                "unexpected error for '{empty}': {err}"
            );
        }
    }

    #[test]
    fn accepts_an_ordinary_nested_path() {
        let toml = "version = 1\ntool = \"anvil\"\n\n[[file]]\npath = \"justfiles/anvil/tools.just\"\nchecksum = \"sha256:x\"\n";
        Manifest::parse(toml).expect("an ordinary nested path must be accepted");
    }
}
