// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::sync::Arc;

use cargo_aprz_protocol::{
    AdvisoryCountsPayload, CatalogBlobKind, CrateCatalogPayload, MonthlyDownloadsPayload, RepoSpec, VersionCatalogPayload,
};
use jiff::civil::Date;
use ohno::{IntoAppError, app_err};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::ingest::framed::{FrameSpan, read_entry, scan_frames};
use crate::storage::{CatalogManifest, FactStore};

/// Plain JSON repository rows belonging to one Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoriesSnapshot {
    /// Distinct canonical repositories referenced by the version snapshot.
    pub(crate) entries: Vec<RepoSpec>,
}

/// Identity of one version that has a nonzero advisory count.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct AdvisoryCatalogEntry {
    /// Crate receiving the advisory counts.
    pub(crate) name: String,
    /// Exact version receiving advisory counts.
    pub(crate) version: String,
}

/// Plain JSON advisory identities belonging to one Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AdvisoriesSnapshot {
    /// Sorted version identities with nonzero advisory counts.
    pub(crate) entries: Vec<AdvisoryCatalogEntry>,
}

/// Validation metadata for one immutable Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct GenerationMetadata {
    /// Generation selected through the manifest.
    pub(crate) generation_id: String,
    /// Unix timestamp at which the generation becomes active.
    pub(crate) published_at: i64,
    /// Number of crate rows.
    pub(crate) crate_count: usize,
    /// Number of exact version rows.
    pub(crate) version_count: usize,
    /// Number of authorized repository identities.
    pub(crate) repository_count: usize,
    /// Number of versions with nonzero advisory counts.
    pub(crate) advisory_count: usize,
    /// Fingerprint of the crates.io input.
    pub(crate) crates_fingerprint: String,
    /// Fingerprint of the `RustSec` input.
    pub(crate) rustsec_fingerprint: String,
}

/// Disk files retained by a loaded full Catalog index.
#[derive(Debug)]
struct SnapshotFiles {
    crates: File,
    versions: File,
    // The directory must be dropped after its open file handles on Windows.
    _temporary: TempDir,
}

/// Compact lookup coordinates for one crate payload.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct CrateIndexEntry {
    name_offset: u32,
    frame_index: u32,
    name_len: u16,
    line_in_frame: u16,
}

/// Compact lookup coordinates for one version payload.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct VersionIndexEntry {
    name_offset: u32,
    frame_index: u32,
    name_len: u16,
    version_len: u16,
    line_in_frame: u16,
}

const _: () = assert!(std::mem::size_of::<CrateIndexEntry>() == 12);
const _: () = assert!(std::mem::size_of::<VersionIndexEntry>() == 16);

/// Materialized compact crate index coordinates from one snapshot scan.
struct CrateIndexData {
    names: Vec<u8>,
    entries: Vec<CrateIndexEntry>,
    frames: Vec<FrameSpan>,
}

/// Materialized compact version index coordinates from one snapshot scan.
struct VersionIndexData {
    names: Vec<u8>,
    entries: Vec<VersionIndexEntry>,
    frames: Vec<FrameSpan>,
    repositories: HashSet<RepoSpec>,
}

/// Validated compact lookups backed by local immutable snapshot files.
#[derive(Debug, Clone)]
pub struct CatalogIndex {
    generation_id: String,
    published_at: i64,
    snapshot_files: Option<Arc<SnapshotFiles>>,
    crate_names: Arc<[u8]>,
    version_names: Arc<[u8]>,
    crates: Arc<[CrateIndexEntry]>,
    versions: Arc<[VersionIndexEntry]>,
    frames: Arc<[FrameSpan]>,
    repositories: Arc<HashSet<RepoSpec>>,
}

impl CatalogIndex {
    /// Builds an empty in-memory index for Origin lock-behavior tests.
    #[cfg(test)]
    pub(crate) fn for_test(generation_id: impl Into<String>, published_at: i64) -> Self {
        Self {
            generation_id: generation_id.into(),
            published_at,
            snapshot_files: None,
            crate_names: Arc::from([]),
            version_names: Arc::from([]),
            crates: Arc::from([]),
            versions: Arc::from([]),
            frames: Arc::from([]),
            repositories: Arc::new(HashSet::default()),
        }
    }

    /// Loads and validates the active generation from Blob Storage.
    ///
    /// # Errors
    ///
    /// Returns an error when Storage or catalog snapshot validation fails.
    pub async fn load_active(store: &FactStore) -> Result<Option<Self>, ohno::AppError> {
        let Some(manifest) = store.read_active_manifest().await? else {
            return Ok(None);
        };
        Self::load(store, &manifest).await.map(Some)
    }

    /// Loads only the active generation's repository authorization index.
    ///
    /// # Errors
    ///
    /// Returns an error when Storage or repository snapshot validation fails.
    pub async fn load_active_repositories(store: &FactStore) -> Result<Option<Self>, ohno::AppError> {
        let Some(manifest) = store.read_active_manifest().await? else {
            return Ok(None);
        };
        let repositories: RepositoriesSnapshot = read_json_blob(store, &manifest, CatalogBlobKind::Repositories).await?;
        let metadata: GenerationMetadata = read_json_blob(store, &manifest, CatalogBlobKind::Generation).await?;
        validate_generation_identity(&metadata, &manifest)?;
        if metadata.repository_count != repositories.entries.len() {
            return Err(app_err!("catalog generation repository count does not match its snapshot"));
        }
        Ok(Some(Self {
            generation_id: manifest.generation_id,
            published_at: manifest.published_at,
            snapshot_files: None,
            crate_names: Arc::from([]),
            version_names: Arc::from([]),
            crates: Arc::from([]),
            versions: Arc::from([]),
            frames: Arc::from([]),
            repositories: Arc::new(validate_repositories(repositories.entries)?),
        }))
    }

    /// Loads and validates one selected manifest without another pointer read.
    ///
    /// # Errors
    ///
    /// Returns an error when a selected snapshot is missing or invalid.
    pub async fn load(store: &FactStore, manifest: &CatalogManifest) -> Result<Self, ohno::AppError> {
        let repositories: RepositoriesSnapshot = read_json_blob(store, manifest, CatalogBlobKind::Repositories).await?;
        let advisories: AdvisoriesSnapshot = read_json_blob(store, manifest, CatalogBlobKind::Advisories).await?;
        let metadata: GenerationMetadata = read_json_blob(store, manifest, CatalogBlobKind::Generation).await?;
        validate_generation_identity(&metadata, manifest)?;
        if metadata.repository_count != repositories.entries.len() || metadata.advisory_count != advisories.entries.len() {
            return Err(app_err!("catalog generation counts do not match its snapshots"));
        }
        let repository_set = validate_repositories(repositories.entries)?;
        let advisory_keys = validate_advisories(&advisories)?;

        let temporary = tempfile::Builder::new()
            .prefix("cargo-aprz-catalog-")
            .tempdir_in(std::env::temp_dir())?;
        let crates_path = temporary.path().join("crates.snapshot");
        let versions_path = temporary.path().join("versions.snapshot");
        require_download(
            store
                .download_generation_blob_to_file(&manifest.generation_id, CatalogBlobKind::Crates, &crates_path)
                .await?,
            manifest,
            CatalogBlobKind::Crates,
        )?;
        require_download(
            store
                .download_generation_blob_to_file(&manifest.generation_id, CatalogBlobKind::Versions, &versions_path)
                .await?,
            manifest,
            CatalogBlobKind::Versions,
        )?;

        let generation_id = manifest.generation_id.clone();
        let published_at = manifest.published_at;
        // Full snapshot scans can take seconds, so they must not occupy Tokio worker threads.
        tokio::task::spawn_blocking(move || {
            let crate_index = index_crates(&crates_path, metadata.crate_count, &metadata.generation_id)?;
            let version_index = index_versions(
                &versions_path,
                &crate_index.names,
                &crate_index.entries,
                advisory_keys,
                &repository_set,
            )?;
            if metadata.version_count != version_index.entries.len() {
                return Err(app_err!("catalog generation version count does not match its snapshot"));
            }
            if version_index.repositories != repository_set {
                return Err(app_err!("catalog repository snapshot does not match version references"));
            }

            let mut frames = crate_index.frames;
            frames.extend(version_index.frames);
            let snapshot_files = SnapshotFiles {
                crates: File::open(&crates_path)?,
                versions: File::open(&versions_path)?,
                _temporary: temporary,
            };
            Ok(Self {
                generation_id,
                published_at,
                snapshot_files: Some(Arc::new(snapshot_files)),
                crate_names: Arc::from(crate_index.names),
                version_names: Arc::from(version_index.names),
                crates: Arc::from(crate_index.entries),
                versions: Arc::from(version_index.entries),
                frames: Arc::from(frames),
                repositories: Arc::new(repository_set),
            })
        })
        .await
        .into_app_err("joining catalog snapshot indexing")?
    }

    /// Returns the selected generation identity.
    #[must_use]
    pub fn generation_id(&self) -> &str {
        &self.generation_id
    }

    /// Returns the generation publication timestamp.
    #[must_use]
    pub const fn published_at(&self) -> i64 {
        self.published_at
    }

    /// Resolves an exact crate catalog URL identity from its snapshot frame.
    ///
    /// # Errors
    ///
    /// Returns an error when snapshot I/O or payload decoding fails.
    pub fn crate_payload(&self, name: &str) -> Result<Option<CrateCatalogPayload>, ohno::AppError> {
        let Some(files) = &self.snapshot_files else {
            return Err(app_err!("catalog index contains repository data only"));
        };
        let index = self
            .crates
            .binary_search_by(|entry| crate_entry_name(entry, &self.crate_names).cmp(name));
        let Ok(index) = index else {
            return Ok(None);
        };
        let entry = &self.crates[index];
        read_entry(&files.crates, self.frames[entry.frame_index as usize], entry.line_in_frame).map(Some)
    }

    /// Resolves an exact version URL identity from its snapshot frame.
    ///
    /// # Errors
    ///
    /// Returns an error when snapshot I/O or payload decoding fails.
    pub fn version_payload(&self, name: &str, version: &str) -> Result<Option<VersionCatalogPayload>, ohno::AppError> {
        let Some(files) = &self.snapshot_files else {
            return Err(app_err!("catalog index contains repository data only"));
        };
        let index = self.versions.binary_search_by(|entry| {
            let (entry_name, entry_version) = version_entry_name(entry, &self.version_names);
            entry_name.cmp(name).then_with(|| entry_version.cmp(version))
        });
        let Ok(index) = index else {
            return Ok(None);
        };
        let entry = &self.versions[index];
        read_entry(
            &files.versions,
            self.frames[crate_frame_count(&self.crates, &self.frames) + entry.frame_index as usize],
            entry.line_in_frame,
        )
        .map(Some)
    }

    /// Returns whether the exact version exists without reading snapshot data.
    #[must_use]
    pub fn contains_version(&self, name: &str, version: &str) -> bool {
        self.versions
            .binary_search_by(|entry| {
                let (entry_name, entry_version) = version_entry_name(entry, &self.version_names);
                entry_name.cmp(name).then_with(|| entry_version.cmp(version))
            })
            .is_ok()
    }

    /// Returns the canonical authorization for an equivalent repository identity.
    #[must_use]
    pub fn authorize_repo(&self, requested: &RepoSpec) -> Option<&RepoSpec> {
        self.repositories.get(requested)
    }
}

async fn read_json_blob<T>(store: &FactStore, manifest: &CatalogManifest, kind: CatalogBlobKind) -> Result<T, ohno::AppError>
where
    T: for<'de> Deserialize<'de>,
{
    let body = store
        .read_generation_blob(&manifest.generation_id, kind)
        .await?
        .ok_or_else(|| app_err!("catalog generation {} is missing {kind}", manifest.generation_id))?;
    Ok(serde_json::from_slice(&body)?)
}

fn validate_generation_identity(metadata: &GenerationMetadata, manifest: &CatalogManifest) -> Result<(), ohno::AppError> {
    if metadata.generation_id != manifest.generation_id || metadata.published_at != manifest.published_at {
        return Err(app_err!("catalog generation metadata does not match the active manifest"));
    }
    Ok(())
}

fn validate_repositories(entries: Vec<RepoSpec>) -> Result<HashSet<RepoSpec>, ohno::AppError> {
    let mut repositories = HashSet::with_capacity(entries.len());
    for repository in entries {
        if !repositories.insert(repository) {
            return Err(app_err!("catalog contains duplicate repository identity"));
        }
    }
    Ok(repositories)
}

fn validate_advisories(advisories: &AdvisoriesSnapshot) -> Result<HashSet<[u8; 16]>, ohno::AppError> {
    let mut keys = HashSet::with_capacity(advisories.entries.len());
    let mut previous = None;
    for entry in &advisories.entries {
        let key = (entry.name.as_str(), entry.version.as_str());
        if previous.is_some_and(|previous: (&str, &str)| previous >= key) {
            return Err(app_err!("catalog advisory snapshot is not sorted and unique"));
        }
        if !keys.insert(identity_hash(&entry.name, &entry.version)) {
            return Err(app_err!("catalog contains duplicate advisory identity"));
        }
        previous = Some(key);
    }
    Ok(keys)
}

fn require_download(exists: bool, manifest: &CatalogManifest, kind: CatalogBlobKind) -> Result<(), ohno::AppError> {
    if exists {
        Ok(())
    } else {
        Err(app_err!("catalog generation {} is missing {kind}", manifest.generation_id))
    }
}

fn index_crates(path: &std::path::Path, expected_count: usize, generation_id: &str) -> Result<CrateIndexData, ohno::AppError> {
    let mut names = Vec::new();
    let mut entries = Vec::with_capacity(expected_count);
    let mut frames = Vec::new();
    scan_frames(path, |span, line_count, frame| {
        let frame_index =
            u32::try_from(frames.len()).into_app_err_with(|| format!("catalog generation {generation_id} has too many crate frames"))?;
        frames.push(span);
        for (line_in_frame, line) in frame_lines(frame, line_count)?.enumerate() {
            let payload: CrateCatalogPayload = serde_json::from_slice(line)?;
            let line_in_frame = u16::try_from(line_in_frame)
                .into_app_err_with(|| format!("catalog generation {generation_id} crate frame line overflow"))?;
            let name_offset =
                u32::try_from(names.len()).into_app_err_with(|| format!("catalog generation {generation_id} crate name pool overflow"))?;
            let name_len = u16::try_from(payload.name.len()).into_app_err("catalog crate name exceeds index field capacity")?;
            names.extend_from_slice(payload.name.as_bytes());
            entries.push(CrateIndexEntry {
                name_offset,
                frame_index,
                name_len,
                line_in_frame,
            });
        }
        Ok(())
    })?;
    if entries.len() != expected_count {
        return Err(app_err!("catalog generation crate count does not match its snapshot"));
    }
    if entries
        .windows(2)
        .any(|pair| crate_entry_name(&pair[0], &names) >= crate_entry_name(&pair[1], &names))
    {
        return Err(app_err!("catalog crate snapshot is not sorted and unique"));
    }
    Ok(CrateIndexData { names, entries, frames })
}

fn index_versions(
    path: &std::path::Path,
    crate_names: &[u8],
    crates: &[CrateIndexEntry],
    mut advisory_keys: HashSet<[u8; 16]>,
    repositories: &HashSet<RepoSpec>,
) -> Result<VersionIndexData, ohno::AppError> {
    let mut names = Vec::new();
    let mut entries = Vec::new();
    let mut frames = Vec::new();
    let mut referenced_repositories = HashSet::new();
    scan_frames(path, |span, line_count, frame| {
        let frame_index = u32::try_from(frames.len()).into_app_err("catalog version frame index overflow")?;
        frames.push(span);
        for (line_in_frame, line) in frame_lines(frame, line_count)?.enumerate() {
            let payload: VersionCatalogPayload = serde_json::from_slice(line)?;
            if crates
                .binary_search_by(|entry| crate_entry_name(entry, crate_names).cmp(payload.name.as_str()))
                .is_err()
            {
                return Err(app_err!("catalog version {}@{} has no crate row", payload.name, payload.version));
            }
            let advisory_key = advisory_keys.remove(&identity_hash(&payload.name, &payload.version));
            if (payload.advisories != AdvisoryCountsPayload::default()) != advisory_key {
                return Err(app_err!(
                    "catalog version {}@{} advisory index does not match its payload",
                    payload.name,
                    payload.version
                ));
            }
            if let Some(repository) = &payload.repo_spec {
                if !repositories.contains(repository) {
                    return Err(app_err!("catalog version references an unknown repository"));
                }
                _ = referenced_repositories.insert(repository.clone());
            }

            let name_offset = u32::try_from(names.len()).into_app_err("catalog version name pool overflow")?;
            let name_len = u16::try_from(payload.name.len()).into_app_err("catalog crate name exceeds index field capacity")?;
            let version_len = u16::try_from(payload.version.len()).into_app_err("catalog version string exceeds index field capacity")?;
            names.extend_from_slice(payload.name.as_bytes());
            names.extend_from_slice(payload.version.as_bytes());
            entries.push(VersionIndexEntry {
                name_offset,
                frame_index,
                name_len,
                version_len,
                line_in_frame: u16::try_from(line_in_frame).into_app_err("catalog version frame line overflow")?,
            });
        }
        Ok(())
    })?;
    if !advisory_keys.is_empty() {
        return Err(app_err!("catalog advisory index contains unknown versions"));
    }
    entries.sort_unstable_by(|left, right| version_entry_name(left, &names).cmp(&version_entry_name(right, &names)));
    if entries
        .windows(2)
        .any(|pair| version_entry_name(&pair[0], &names) >= version_entry_name(&pair[1], &names))
    {
        return Err(app_err!("catalog contains duplicate version identity"));
    }
    Ok(VersionIndexData {
        names,
        entries,
        frames,
        repositories: referenced_repositories,
    })
}

fn frame_lines(frame: &[u8], line_count: u16) -> Result<impl Iterator<Item = &[u8]>, ohno::AppError> {
    let lines = frame
        .strip_suffix(b"\n")
        .ok_or_else(|| app_err!("framed Catalog snapshot frame is not newline terminated"))?;
    let iterator = lines.split(|byte| *byte == b'\n');
    if iterator.clone().count() != usize::from(line_count) {
        return Err(app_err!("framed Catalog snapshot line count is inconsistent"));
    }
    Ok(iterator)
}

fn crate_entry_name<'a>(entry: &CrateIndexEntry, pool: &'a [u8]) -> &'a str {
    let start = entry.name_offset as usize;
    let end = start
        .checked_add(usize::from(entry.name_len))
        .expect("validated compact crate index range must remain in bounds");
    std::str::from_utf8(&pool[start..end]).expect("catalog crate names were validated as UTF-8")
}

fn version_entry_name<'a>(entry: &VersionIndexEntry, pool: &'a [u8]) -> (&'a str, &'a str) {
    let start = entry.name_offset as usize;
    let name_end = start
        .checked_add(usize::from(entry.name_len))
        .expect("validated compact version name range must remain in bounds");
    let end = name_end
        .checked_add(usize::from(entry.version_len))
        .expect("validated compact version range must remain in bounds");
    let name = std::str::from_utf8(&pool[start..name_end]).expect("catalog crate names were validated as UTF-8");
    let version = std::str::from_utf8(&pool[name_end..end]).expect("catalog versions were validated as UTF-8");
    (name, version)
}

fn crate_frame_count(entries: &[CrateIndexEntry], frames: &[FrameSpan]) -> usize {
    // Version frame coordinates are relative to the version snapshot. The first
    // version frame follows every distinct frame referenced by crate entries.
    let used = entries.last().map_or(0, |entry| entry.frame_index as usize + 1);
    debug_assert!(used <= frames.len());
    used
}

fn identity_hash(name: &str, version: &str) -> [u8; 16] {
    let mut hash = blake3::Hasher::new();
    hash.update(name.as_bytes());
    hash.update(&[0]);
    hash.update(version.as_bytes());
    hash.finalize().as_bytes()[..16]
        .try_into()
        .expect("Blake3 hash prefix is always sixteen bytes")
}

/// The civil months that intersect one rolling download window.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MonthWindow {
    months: [(i16, i8); 5],
    len: usize,
}

impl MonthWindow {
    /// Builds the compact month calendar for the supported rolling window.
    pub(crate) fn new(published_at: i64, days: i64) -> Result<Self, ohno::AppError> {
        let end = super::source::cutoff_date(published_at, 0)?;
        let start = super::source::cutoff_date(published_at, days)?;
        let start_month = i32::from(start.year())
            .saturating_mul(12)
            .saturating_add(i32::from(start.month() - 1));
        let end_month = i32::from(end.year()).saturating_mul(12).saturating_add(i32::from(end.month() - 1));
        let len = end_month
            .checked_sub(start_month)
            .and_then(|difference| usize::try_from(difference).ok())
            .and_then(|difference| difference.checked_add(1))
            .ok_or_else(|| app_err!("catalog download window month range is invalid"))?;
        if len > 5 {
            return Err(app_err!("catalog download window spans too many civil months"));
        }
        let mut months = [(0, 0); 5];
        for (offset, slot) in months.iter_mut().take(len).enumerate() {
            let month = start_month
                .checked_add(i32::try_from(offset).expect("window offset fits because len is bounded"))
                .ok_or_else(|| app_err!("catalog download window month overflow"))?;
            *slot = (
                i16::try_from(month / 12).into_app_err("catalog download window year overflow")?,
                i8::try_from((month % 12) + 1).into_app_err("catalog download window month overflow")?,
            );
        }
        Ok(Self { months, len })
    }

    /// Returns the fixed-array position when a date belongs to this window.
    pub(crate) fn index(self, date: Date) -> Option<usize> {
        self.months[..self.len]
            .iter()
            .position(|month| *month == (date.year(), date.month()))
    }

    /// Materializes sparse month totals in chronological order.
    pub(crate) fn payload(self, values: &[u64; 5]) -> Vec<MonthlyDownloadsPayload> {
        self.months[..self.len]
            .iter()
            .zip(values)
            .filter(|(_, downloads)| **downloads != 0)
            .map(|(&(year, month), &downloads)| MonthlyDownloadsPayload {
                month: format!("{year:04}-{month:02}"),
                downloads,
            })
            .collect()
    }
}

/// Mutable sparse monthly totals used while producing crate summaries.
#[derive(Debug, Clone, Default)]
pub(crate) struct MonthlyDownloads {
    values: BTreeMap<(i16, i8), u64>,
}

impl MonthlyDownloads {
    /// Adds one wire month and its pre-aggregated total.
    pub(crate) fn add(&mut self, month: &str, downloads: u64) -> Result<(), ohno::AppError> {
        let date = format!("{month}-01").parse::<Date>().map_err(|cause| app_err!("{cause}"))?;
        *self.values.entry((date.year(), date.month())).or_default() += downloads;
        Ok(())
    }

    /// Materializes the wire payload in chronological order.
    pub(crate) fn into_payload(self) -> Vec<MonthlyDownloadsPayload> {
        self.values
            .into_iter()
            .map(|((year, month), downloads)| MonthlyDownloadsPayload {
                month: format!("{year:04}-{month:02}"),
                downloads,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::MonthWindow;

    #[test]
    fn month_window_includes_five_months_for_non_leap_year_boundary() {
        let published_at = "2026-05-01T00:00:00Z".parse::<Timestamp>().expect("timestamp parses").as_second();

        let window = MonthWindow::new(published_at, 90).expect("window is valid");

        assert_eq!(window.months[..window.len], [(2026, 1), (2026, 2), (2026, 3), (2026, 4), (2026, 5)]);
    }
}
