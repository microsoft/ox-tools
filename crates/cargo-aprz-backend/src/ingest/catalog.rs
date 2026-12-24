// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, HashMap, HashSet};

use cargo_aprz_protocol::{CatalogBlobKind, CrateCatalogPayload, RepoSpec, VersionCatalogPayload};
use ohno::app_err;
use serde::{Deserialize, Serialize};

use crate::storage::{CatalogGenerationBlobs, CatalogManifest, FactStore};

/// Immutable crate rows serialized into a Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CratesSnapshot {
    /// Crate payloads in canonical name order.
    pub(crate) entries: Vec<CrateCatalogPayload>,
}

/// Immutable version rows serialized into a Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VersionsSnapshot {
    /// Version payloads in exact URL-identity order.
    pub(crate) entries: Vec<VersionCatalogPayload>,
}

/// Immutable repository authorization rows serialized into a Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RepositoriesSnapshot {
    /// Distinct canonical repositories referenced by the catalog.
    pub(crate) entries: Vec<RepoSpec>,
}

/// One advisory association retained for Catalog validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdvisoryCatalogEntry {
    /// Crate receiving the advisory counts.
    pub(crate) name: String,
    /// Exact version receiving version-specific counts.
    pub(crate) version: String,
}

/// Immutable advisory association index serialized into a Catalog Generation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AdvisoriesSnapshot {
    /// Catalog version identities that received advisory processing.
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
    /// Number of advisory-indexed versions.
    pub(crate) advisory_count: usize,
    /// Fingerprint of the crates.io input.
    pub(crate) crates_fingerprint: String,
    /// Fingerprint of the `RustSec` input.
    pub(crate) rustsec_fingerprint: String,
}

/// Complete validated snapshots before durable publication.
#[derive(Debug, Clone)]
pub(crate) struct CatalogGeneration {
    generation_id: String,
    published_at: i64,
    crates_fingerprint: String,
    rustsec_fingerprint: String,
    crates: CratesSnapshot,
    versions: VersionsSnapshot,
    repositories: RepositoriesSnapshot,
    advisories: AdvisoriesSnapshot,
}

impl CatalogGeneration {
    /// Builds a generation from fully assembled catalog payloads.
    pub(crate) fn new(
        generation_id: String,
        published_at: i64,
        crates_fingerprint: String,
        rustsec_fingerprint: String,
        mut crates: Vec<CrateCatalogPayload>,
        mut versions: Vec<VersionCatalogPayload>,
    ) -> Result<Self, ohno::AppError> {
        crates.sort_by(|left, right| left.name.cmp(&right.name));
        versions.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));
        let mut repositories = versions
            .iter()
            .filter_map(|version| version.repo_spec.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        repositories.sort_by_key(ToString::to_string);
        let advisories = AdvisoriesSnapshot {
            entries: versions
                .iter()
                .map(|version| AdvisoryCatalogEntry {
                    name: version.name.clone(),
                    version: version.version.clone(),
                })
                .collect(),
        };
        let generation = Self {
            generation_id,
            published_at,
            crates_fingerprint,
            rustsec_fingerprint,
            crates: CratesSnapshot { entries: crates },
            versions: VersionsSnapshot { entries: versions },
            repositories: RepositoriesSnapshot { entries: repositories },
            advisories,
        };
        _ = generation.index()?;
        Ok(generation)
    }

    /// Returns an in-memory index after validating every snapshot relationship.
    pub(crate) fn index(&self) -> Result<CatalogIndex, ohno::AppError> {
        CatalogIndex::from_snapshots(
            self.generation_id.clone(),
            self.published_at,
            &self.crates,
            &self.versions,
            &self.repositories,
            &self.advisories,
        )
    }

    /// Serializes the five validated immutable blobs.
    pub(crate) fn into_blobs(self) -> Result<CatalogGenerationBlobs, ohno::AppError> {
        let metadata = GenerationMetadata {
            generation_id: self.generation_id.clone(),
            published_at: self.published_at,
            crate_count: self.crates.entries.len(),
            version_count: self.versions.entries.len(),
            repository_count: self.repositories.entries.len(),
            advisory_count: self.advisories.entries.len(),
            crates_fingerprint: self.crates_fingerprint,
            rustsec_fingerprint: self.rustsec_fingerprint,
        };
        Ok(CatalogGenerationBlobs {
            crates: serde_json::to_vec(&self.crates)?,
            versions: serde_json::to_vec(&self.versions)?,
            repositories: serde_json::to_vec(&self.repositories)?,
            advisories: serde_json::to_vec(&self.advisories)?,
            generation: serde_json::to_vec(&metadata)?,
        })
    }

    /// Publishes this generation and advances the active manifest.
    pub(crate) async fn publish(self, store: &FactStore) -> Result<(), ohno::AppError> {
        let generation_id = self.generation_id.clone();
        let published_at = self.published_at;
        store
            .publish_catalog_generation(&generation_id, published_at, self.into_blobs()?)
            .await
    }
}

/// Validated O(1) lookups over the active Catalog Generation.
#[derive(Debug, Clone)]
pub struct CatalogIndex {
    generation_id: String,
    published_at: i64,
    crates: HashMap<String, CrateCatalogPayload>,
    versions: HashMap<(String, String), VersionCatalogPayload>,
    repositories: HashSet<RepoSpec>,
}

impl CatalogIndex {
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

    /// Loads the active generation's repository authorization index.
    ///
    /// # Errors
    ///
    /// Returns an error when Storage or repository snapshot validation fails.
    pub async fn load_active_repositories(store: &FactStore) -> Result<Option<Self>, ohno::AppError> {
        let Some(manifest) = store.read_active_manifest().await? else {
            return Ok(None);
        };
        let read = async |kind| {
            store
                .read_generation_blob(&manifest.generation_id, kind)
                .await?
                .ok_or_else(|| app_err!("catalog generation {} is missing {kind}", manifest.generation_id))
        };
        let repositories: RepositoriesSnapshot = serde_json::from_slice(&read(CatalogBlobKind::Repositories).await?)?;
        let metadata: GenerationMetadata = serde_json::from_slice(&read(CatalogBlobKind::Generation).await?)?;
        if metadata.generation_id != manifest.generation_id || metadata.published_at != manifest.published_at {
            return Err(app_err!("catalog generation metadata does not match the active manifest"));
        }
        if metadata.repository_count != repositories.entries.len() {
            return Err(app_err!("catalog generation repository count does not match its snapshot"));
        }
        let mut repository_set = HashSet::with_capacity(repositories.entries.len());
        for repository in repositories.entries {
            if !repository_set.insert(repository) {
                return Err(app_err!("catalog contains duplicate repository identity"));
            }
        }
        Ok(Some(Self {
            generation_id: manifest.generation_id,
            published_at: manifest.published_at,
            crates: HashMap::new(),
            versions: HashMap::new(),
            repositories: repository_set,
        }))
    }

    /// Loads and validates one selected manifest without another pointer read.
    ///
    /// # Errors
    ///
    /// Returns an error when a selected snapshot is missing or invalid.
    pub async fn load(store: &FactStore, manifest: &CatalogManifest) -> Result<Self, ohno::AppError> {
        let read = async |kind| {
            store
                .read_generation_blob(&manifest.generation_id, kind)
                .await?
                .ok_or_else(|| app_err!("catalog generation {} is missing {kind}", manifest.generation_id))
        };
        let crates: CratesSnapshot = serde_json::from_slice(&read(CatalogBlobKind::Crates).await?)?;
        let versions: VersionsSnapshot = serde_json::from_slice(&read(CatalogBlobKind::Versions).await?)?;
        let repositories: RepositoriesSnapshot = serde_json::from_slice(&read(CatalogBlobKind::Repositories).await?)?;
        let advisories: AdvisoriesSnapshot = serde_json::from_slice(&read(CatalogBlobKind::Advisories).await?)?;
        let metadata: GenerationMetadata = serde_json::from_slice(&read(CatalogBlobKind::Generation).await?)?;
        if metadata.generation_id != manifest.generation_id || metadata.published_at != manifest.published_at {
            return Err(app_err!("catalog generation metadata does not match the active manifest"));
        }
        if metadata.crate_count != crates.entries.len()
            || metadata.version_count != versions.entries.len()
            || metadata.repository_count != repositories.entries.len()
            || metadata.advisory_count != advisories.entries.len()
        {
            return Err(app_err!("catalog generation counts do not match its snapshots"));
        }
        Self::from_snapshots(
            manifest.generation_id.clone(),
            manifest.published_at,
            &crates,
            &versions,
            &repositories,
            &advisories,
        )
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

    /// Resolves an exact crate catalog URL identity.
    #[must_use]
    pub fn crate_payload(&self, name: &str) -> Option<&CrateCatalogPayload> {
        self.crates.get(name)
    }

    /// Resolves an exact version URL identity, including build metadata and case.
    #[must_use]
    pub fn version_payload(&self, name: &str, version: &str) -> Option<&VersionCatalogPayload> {
        self.versions.get(&(name.to_owned(), version.to_owned()))
    }

    /// Returns the canonical authorization for an equivalent repository identity.
    #[must_use]
    pub fn authorize_repo(&self, requested: &RepoSpec) -> Option<&RepoSpec> {
        self.repositories.get(requested)
    }

    fn from_snapshots(
        generation_id: String,
        published_at: i64,
        crates: &CratesSnapshot,
        versions: &VersionsSnapshot,
        repositories: &RepositoriesSnapshot,
        advisories: &AdvisoriesSnapshot,
    ) -> Result<Self, ohno::AppError> {
        let mut crate_map = HashMap::with_capacity(crates.entries.len());
        for crate_payload in &crates.entries {
            if crate_map.insert(crate_payload.name.clone(), crate_payload.clone()).is_some() {
                return Err(app_err!("catalog contains duplicate crate identity {}", crate_payload.name));
            }
        }
        let mut version_map = HashMap::with_capacity(versions.entries.len());
        let mut advisory_keys = HashSet::with_capacity(advisories.entries.len());
        for advisory in &advisories.entries {
            if !advisory_keys.insert((advisory.name.clone(), advisory.version.clone())) {
                return Err(app_err!("catalog contains duplicate advisory identity"));
            }
        }
        for version in &versions.entries {
            if !crate_map.contains_key(&version.name) {
                return Err(app_err!("catalog version {}@{} has no crate row", version.name, version.version));
            }
            let key = (version.name.clone(), version.version.clone());
            if !advisory_keys.contains(&key) {
                return Err(app_err!(
                    "catalog version {}@{} has no advisory index",
                    version.name,
                    version.version
                ));
            }
            if version_map.insert(key, version.clone()).is_some() {
                return Err(app_err!("catalog contains duplicate version identity"));
            }
        }
        if advisory_keys.len() != version_map.len() {
            return Err(app_err!("catalog advisory index contains unknown versions"));
        }
        let mut repository_set = HashSet::with_capacity(repositories.entries.len());
        for repository in &repositories.entries {
            if !repository_set.insert(repository.clone()) {
                return Err(app_err!("catalog contains duplicate repository identity"));
            }
        }
        let expected_repositories = versions
            .entries
            .iter()
            .filter_map(|version| version.repo_spec.as_ref())
            .collect::<HashSet<_>>();
        if expected_repositories.len() != repository_set.len()
            || !expected_repositories.into_iter().all(|repo| repository_set.contains(repo))
        {
            return Err(app_err!("catalog repository snapshot does not match version references"));
        }
        Ok(Self {
            generation_id,
            published_at,
            crates: crate_map,
            versions: version_map,
            repositories: repository_set,
        })
    }
}

/// BTree-ordered monthly downloads make catalog JSON stable across ingestion.
#[derive(Debug, Clone, Default)]
pub(crate) struct MonthlyDownloads {
    values: BTreeMap<String, u64>,
}

impl MonthlyDownloads {
    /// Adds one daily download observation to its civil month.
    pub(crate) fn add(&mut self, month: String, downloads: u64) {
        *self.values.entry(month).or_default() += downloads;
    }

    /// Materializes the wire payload in chronological order.
    pub(crate) fn into_payload(self) -> Vec<cargo_aprz_protocol::MonthlyDownloadsPayload> {
        self.values
            .into_iter()
            .map(|(month, downloads)| cargo_aprz_protocol::MonthlyDownloadsPayload { month, downloads })
            .collect()
    }
}
