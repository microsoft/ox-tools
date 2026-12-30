// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use cargo_aprz_protocol::{ArtifactEnvelope, CatalogBlobKind, catalog_manifest_blob_path, encode_storage_key};
use ohno::app_err;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::rate_control::ServiceRateState;
use crate::storage::auth::StorageAuth;
use crate::storage::blob::BlobClient;
use crate::storage::endpoints::StorageEndpoints;
use crate::storage::queue::{DequeuedMessage, QueueClient};
use crate::storage::table::{EntityInsert, EntityReplace, TableClient};

/// The active generation plus retained historical generations stay below this limit.
const CATALOG_CONTAINER_GENERATION_LIMIT: usize = 10;
const LAST_REQUEST_THROTTLE_SECS: i64 = 24 * 60 * 60;
const ACTIVE_TARGET_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;
const SERVICE_RATE_CAS_ATTEMPTS: usize = 5;

/// Storage resource names used by one `FactStore` instance.
///
/// The default names preserve the production layout. Isolated names let
/// concurrent integration runs share an account without sharing data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageNames {
    container: String,
    target_tracking_table: String,
    job_claims_table: String,
    service_rate_table: String,
    ondemand_queue: String,
    refresh_queue: String,
    poison_queue: String,
}

impl StorageNames {
    /// Creates production-style names in the selected Blob container.
    #[must_use]
    pub fn from_container(container: impl Into<String>) -> Self {
        Self {
            container: container.into(),
            ..Self::default()
        }
    }

    /// Creates Azure-valid isolated names from a lowercase alphanumeric suffix.
    pub fn isolated(suffix: &str) -> Result<Self, ohno::AppError> {
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()) {
            return Err(app_err!(
                "storage isolation suffix must contain only lowercase ASCII letters and digits"
            ));
        }
        if suffix.len() > 32 {
            return Err(app_err!("storage isolation suffix must not exceed 32 characters"));
        }
        Ok(Self {
            container: format!("aprz-it-{suffix}"),
            target_tracking_table: format!("TargetTracking{suffix}"),
            job_claims_table: format!("JobClaims{suffix}"),
            service_rate_table: format!("ServiceRateState{suffix}"),
            ondemand_queue: format!("jobs-ondemand-{suffix}"),
            refresh_queue: format!("jobs-refresh-{suffix}"),
            poison_queue: format!("jobs-poison-{suffix}"),
        })
    }

    /// Returns the Blob container name.
    #[must_use]
    #[inline]
    pub fn container(&self) -> &str {
        &self.container
    }

    /// Returns the target tracking Table name.
    #[must_use]
    #[inline]
    pub fn target_tracking_table(&self) -> &str {
        &self.target_tracking_table
    }

    /// Returns the Job Claim Table name.
    #[must_use]
    #[inline]
    pub fn job_claims_table(&self) -> &str {
        &self.job_claims_table
    }

    /// Returns the GitHub quota Table name.
    #[must_use]
    #[inline]
    pub fn github_quota_table(&self) -> &str {
        &self.service_rate_table
    }

    /// Returns the shared service rate state Table name.
    #[must_use]
    #[inline]
    pub fn service_rate_table(&self) -> &str {
        &self.service_rate_table
    }

    /// Returns the on-demand Queue name.
    #[must_use]
    #[inline]
    pub fn ondemand_queue(&self) -> &str {
        &self.ondemand_queue
    }

    /// Returns the refresh Queue name.
    #[must_use]
    #[inline]
    pub fn refresh_queue(&self) -> &str {
        &self.refresh_queue
    }

    /// Returns the poison Queue name.
    #[must_use]
    #[inline]
    pub fn poison_queue(&self) -> &str {
        &self.poison_queue
    }
}

impl Default for StorageNames {
    fn default() -> Self {
        Self {
            container: "aprz".to_owned(),
            target_tracking_table: "TargetTracking".to_owned(),
            job_claims_table: "JobClaims".to_owned(),
            service_rate_table: "ServiceRateState".to_owned(),
            ondemand_queue: "jobs-ondemand".to_owned(),
            refresh_queue: "jobs-refresh".to_owned(),
            poison_queue: "jobs-poison".to_owned(),
        }
    }
}

/// The active immutable Catalog Generation pointer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogManifest {
    /// Immutable generation selected by the manifest pointer.
    pub generation_id: String,
    /// Unix timestamp at which the generation became active.
    pub published_at: i64,
}

/// Complete contents of the five immutable Catalog Generation blobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogGenerationBlobs {
    /// Complete crate identity and metadata snapshot.
    pub crates: Vec<u8>,
    /// Complete version metadata snapshot.
    pub versions: Vec<u8>,
    /// Canonical repository index snapshot.
    pub repositories: Vec<u8>,
    /// Complete advisory association snapshot.
    pub advisories: Vec<u8>,
    /// Generation metadata and validation details.
    pub generation: Vec<u8>,
}

/// File-backed contents of the five immutable Catalog Generation blobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogGenerationFiles {
    /// Framed crate identity and metadata snapshot.
    pub crates: PathBuf,
    /// Framed version metadata snapshot.
    pub versions: PathBuf,
    /// Canonical repository index snapshot.
    pub repositories: PathBuf,
    /// Nonzero advisory association snapshot.
    pub advisories: PathBuf,
    /// Generation metadata and validation details.
    pub generation: PathBuf,
}

/// A compact queue command for one independently collected target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobMessage {
    /// Artifact class that selects the worker implementation.
    pub job_kind: String,
    /// Canonical storage identity of the requested target.
    pub target_key: String,
    /// Unix timestamp at which the queue message was created.
    pub enqueued_at: i64,
    /// Request correlation identifier retained across queue deferrals.
    #[serde(default)]
    pub correlation_id: String,
}

/// Result of attempting to create or take over an expiring Claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// The caller owns a new or renewed Claim.
    Acquired {
        /// Unix timestamp at which this claim was created.
        created_at: i64,
    },
    /// Another caller still owns the Claim.
    Rejected {
        /// Unix timestamp at which the active claim was created.
        created_at: i64,
    },
}

/// One repository target eligible for scheduled refresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRefresh {
    /// Artifact class eligible for refresh.
    #[serde(rename = "PartitionKey")]
    pub job_kind: String,
    /// Canonical target identity.
    #[serde(rename = "RowKey")]
    pub target_key: String,
    /// Most recent Origin demand recorded for the target.
    #[serde(default, deserialize_with = "deserialize_int64")]
    pub last_requested_at: i64,
    /// Next scheduled refresh time.
    #[serde(default, deserialize_with = "deserialize_int64")]
    pub next_refresh_at: i64,
}

/// Result of copying a failed message to the poison queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoisonMessageOutcome {
    /// The poison copy exists and the source message was deleted.
    Moved,
}

/// Domain store that composes Blob, Table, and Queue service adapters.
#[derive(Clone, Debug)]
pub struct FactStore {
    blob: BlobClient,
    table: TableClient,
    queue: QueueClient,
    names: StorageNames,
}

impl FactStore {
    /// Creates the domain store for a validated endpoint and authentication mode.
    #[must_use]
    pub fn new(endpoints: StorageEndpoints, auth: StorageAuth, container: impl Into<String>) -> Self {
        Self::with_names(endpoints, auth, StorageNames::from_container(container))
    }

    /// Creates the domain store with explicit Storage resource names.
    #[must_use]
    pub fn with_names(endpoints: StorageEndpoints, auth: StorageAuth, names: StorageNames) -> Self {
        Self {
            blob: BlobClient::new(endpoints.clone(), auth.clone(), names.container.clone()),
            table: TableClient::new(endpoints.clone(), auth.clone()),
            queue: QueueClient::new(endpoints, auth),
            names,
        }
    }

    /// Creates all Blob, Table, and Queue resources used by the backend.
    pub async fn ensure_schema(&self) -> Result<(), ohno::AppError> {
        self.blob.ensure_container().await?;
        self.table.ensure_table(&self.names.target_tracking_table).await?;
        self.table.ensure_table(&self.names.job_claims_table).await?;
        self.table.ensure_table(&self.names.service_rate_table).await?;
        self.queue.ensure_queue(&self.names.ondemand_queue).await?;
        self.queue.ensure_queue(&self.names.refresh_queue).await?;
        self.queue.ensure_queue(&self.names.poison_queue).await?;
        Ok(())
    }

    /// Deletes all resources used by the backend after attempting every delete.
    pub async fn delete_schema(&self) -> Result<(), ohno::AppError> {
        let mut failures = Vec::new();
        if let Err(error) = self.blob.delete_container().await {
            failures.push(error.to_string());
        }
        for table in [
            &self.names.target_tracking_table,
            &self.names.job_claims_table,
            &self.names.service_rate_table,
        ] {
            if let Err(error) = self.table.delete_table(table).await {
                failures.push(error.to_string());
            }
        }
        for queue in [&self.names.ondemand_queue, &self.names.refresh_queue, &self.names.poison_queue] {
            if let Err(error) = self.queue.delete_queue(queue).await {
                failures.push(error.to_string());
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(app_err!(
                "one or more Storage resources could not be deleted: {}",
                failures.join("; ")
            ))
        }
    }

    /// Returns the Storage resource names used by this store.
    #[must_use]
    #[inline]
    pub fn names(&self) -> &StorageNames {
        &self.names
    }

    /// Publishes a complete generation and atomically advances the manifest.
    pub async fn publish_catalog_generation(
        &self,
        generation_id: &str,
        published_at: i64,
        blobs: CatalogGenerationBlobs,
    ) -> Result<(), ohno::AppError> {
        let members = [
            (CatalogBlobKind::Crates, blobs.crates),
            (CatalogBlobKind::Versions, blobs.versions),
            (CatalogBlobKind::Repositories, blobs.repositories),
            (CatalogBlobKind::Advisories, blobs.advisories),
            (CatalogBlobKind::Generation, blobs.generation),
        ];
        for (kind, body) in members {
            let created = self
                .blob
                .put_blob_if_absent(&generation_blob_path(generation_id, kind), body)
                .await?;
            if !created {
                return Err(app_err!("Catalog generation {generation_id} already exists"));
            }
        }
        let manifest = CatalogManifest {
            generation_id: generation_id.to_owned(),
            published_at,
        };
        self.blob
            .put_blob(catalog_manifest_blob_path(), serde_json::to_vec(&manifest)?)
            .await?;
        self.prune_catalog_generations(generation_id).await
    }

    /// Streams a file-backed generation into immutable Blobs and advances the manifest.
    pub async fn publish_catalog_generation_from_files(
        &self,
        generation_id: &str,
        published_at: i64,
        files: &CatalogGenerationFiles,
    ) -> Result<(), ohno::AppError> {
        let members = [
            (CatalogBlobKind::Crates, &files.crates),
            (CatalogBlobKind::Versions, &files.versions),
            (CatalogBlobKind::Repositories, &files.repositories),
            (CatalogBlobKind::Advisories, &files.advisories),
            (CatalogBlobKind::Generation, &files.generation),
        ];
        for (kind, source) in members {
            let created = self
                .blob
                .put_blob_file_if_absent(&generation_blob_path(generation_id, kind), source)
                .await?;
            if !created {
                return Err(app_err!("Catalog generation {generation_id} already exists"));
            }
        }
        let manifest = CatalogManifest {
            generation_id: generation_id.to_owned(),
            published_at,
        };
        self.blob
            .put_blob(catalog_manifest_blob_path(), serde_json::to_vec(&manifest)?)
            .await?;
        self.prune_catalog_generations(generation_id).await
    }

    /// Reads the currently active Catalog manifest.
    pub async fn read_active_manifest(&self) -> Result<Option<CatalogManifest>, ohno::AppError> {
        self.blob
            .get_blob(catalog_manifest_blob_path())
            .await?
            .map(|body| -> Result<CatalogManifest, ohno::AppError> { Ok(serde_json::from_slice(&body)?) })
            .transpose()
    }

    /// Reads one immutable member of an active or historical generation.
    pub async fn read_generation_blob(&self, generation_id: &str, kind: CatalogBlobKind) -> Result<Option<Vec<u8>>, ohno::AppError> {
        self.blob
            .get_blob(&generation_blob_path(generation_id, kind))
            .await
            .map(|body| body.map(Vec::from))
    }

    /// Streams one immutable generation member into a local file.
    pub async fn download_generation_blob_to_file(
        &self,
        generation_id: &str,
        kind: CatalogBlobKind,
        destination: &Path,
    ) -> Result<bool, ohno::AppError> {
        self.blob
            .download_blob_to_file(&generation_blob_path(generation_id, kind), destination)
            .await
    }

    /// Reads and validates one durable worker artifact.
    pub async fn read_artifact<T>(&self, blob_path: &str) -> Result<Option<ArtifactEnvelope<T>>, ohno::AppError>
    where
        T: DeserializeOwned,
    {
        self.blob
            .get_blob(blob_path)
            .await?
            .map(|body| -> Result<ArtifactEnvelope<T>, ohno::AppError> { Ok(serde_json::from_slice(&body)?) })
            .transpose()
    }

    /// Reads one worker artifact and the `ETag` guarding its next conditional write.
    pub async fn read_artifact_with_etag<T>(&self, blob_path: &str) -> Result<Option<(ArtifactEnvelope<T>, String)>, ohno::AppError>
    where
        T: DeserializeOwned,
    {
        self.blob
            .get_blob_with_etag(blob_path)
            .await?
            .map(|(body, etag)| -> Result<(ArtifactEnvelope<T>, String), ohno::AppError> { Ok((serde_json::from_slice(&body)?, etag)) })
            .transpose()
    }

    /// Replaces one durable worker artifact envelope.
    pub async fn write_artifact<T>(&self, blob_path: &str, envelope: &ArtifactEnvelope<T>) -> Result<(), ohno::AppError>
    where
        T: Serialize + Sync,
    {
        self.blob.put_blob(blob_path, serde_json::to_vec(envelope)?).await
    }

    /// Creates one artifact only when the blob is absent.
    pub async fn write_artifact_if_absent<T>(&self, blob_path: &str, envelope: &ArtifactEnvelope<T>) -> Result<bool, ohno::AppError>
    where
        T: Serialize + Sync,
    {
        self.blob.put_blob_if_absent(blob_path, serde_json::to_vec(envelope)?).await
    }

    /// Replaces one artifact only when `etag` still identifies the current blob.
    pub async fn write_artifact_if_match<T>(
        &self,
        blob_path: &str,
        etag: &str,
        envelope: &ArtifactEnvelope<T>,
    ) -> Result<bool, ohno::AppError>
    where
        T: Serialize + Sync,
    {
        self.blob.put_blob_if_match(blob_path, etag, serde_json::to_vec(envelope)?).await
    }

    /// Atomically acquires an absent Claim or takes over an expired Claim.
    pub async fn try_acquire_claim(
        &self,
        kind: &str,
        target_key: &str,
        now_secs: i64,
        ttl_secs: i64,
        token: &str,
    ) -> Result<ClaimOutcome, ohno::AppError> {
        let partition_key = encode_storage_key(kind);
        let row_key = encode_storage_key(target_key);
        let claim = ClaimEntity::new(&partition_key, &row_key, now_secs, now_secs.saturating_add(ttl_secs), token);
        if let Some((existing, etag)) = self
            .table
            .get_entity::<ClaimEntity>(&self.names.job_claims_table, &partition_key, &row_key)
            .await?
        {
            if existing.claim_expires_at > now_secs {
                return Ok(ClaimOutcome::Rejected {
                    created_at: existing.created_at,
                });
            }
            return match self
                .table
                .replace_entity(&self.names.job_claims_table, &partition_key, &row_key, &etag, &claim)
                .await?
            {
                EntityReplace::Replaced => Ok(ClaimOutcome::Acquired { created_at: now_secs }),
                EntityReplace::PreconditionFailed => Ok(ClaimOutcome::Rejected {
                    created_at: self.read_claim_created_at(&partition_key, &row_key).await?.unwrap_or_default(),
                }),
            };
        }
        match self.table.insert_entity(&self.names.job_claims_table, &claim).await? {
            EntityInsert::Created => Ok(ClaimOutcome::Acquired { created_at: now_secs }),
            EntityInsert::Conflict => Ok(ClaimOutcome::Rejected {
                created_at: self.read_claim_created_at(&partition_key, &row_key).await?.unwrap_or_default(),
            }),
        }
    }

    async fn read_claim_created_at(&self, partition_key: &str, row_key: &str) -> Result<Option<i64>, ohno::AppError> {
        Ok(self
            .table
            .get_entity::<ClaimEntity>(&self.names.job_claims_table, partition_key, row_key)
            .await?
            .map(|(claim, _)| claim.created_at))
    }

    /// Releases a Claim when the caller still owns its token.
    pub async fn release_claim(&self, kind: &str, target_key: &str, token: &str) -> Result<(), ohno::AppError> {
        let partition_key = encode_storage_key(kind);
        let row_key = encode_storage_key(target_key);
        let Some((claim, etag)) = self
            .table
            .get_entity::<ClaimEntity>(&self.names.job_claims_table, &partition_key, &row_key)
            .await?
        else {
            return Ok(());
        };
        if claim.enqueue_token != token {
            return Ok(());
        }
        self.table
            .delete_entity_if_match(&self.names.job_claims_table, &partition_key, &row_key, &etag)
            .await
    }

    /// Moves an existing repository tracking row to its next refresh time.
    pub async fn advance_target_refresh(&self, kind: &str, target_key: &str, next_refresh_at: i64) -> Result<(), ohno::AppError> {
        let partition_key = encode_storage_key(kind);
        let row_key = encode_storage_key(target_key);
        for _ in 0..2 {
            let Some((existing, etag)) = self
                .table
                .get_entity::<TrackingEntity>(&self.names.target_tracking_table, &partition_key, &row_key)
                .await?
            else {
                return Ok(());
            };
            let replacement = TrackingEntity::new(&partition_key, &row_key, existing.last_requested_at, next_refresh_at);
            if self
                .table
                .replace_entity(&self.names.target_tracking_table, &partition_key, &row_key, &etag, &replacement)
                .await?
                == EntityReplace::Replaced
            {
                return Ok(());
            }
        }
        Err(app_err!("target tracking changed repeatedly while advancing refresh time"))
    }

    /// Records Origin demand while throttling writes to once per day.
    pub async fn record_target_activity(
        &self,
        kind: &str,
        target_key: &str,
        now_secs: i64,
        refresh_interval_secs: i64,
    ) -> Result<(), ohno::AppError> {
        let partition_key = encode_storage_key(kind);
        let row_key = encode_storage_key(target_key);
        for _ in 0..2 {
            if let Some((existing, etag)) = self
                .table
                .get_entity::<TrackingEntity>(&self.names.target_tracking_table, &partition_key, &row_key)
                .await?
            {
                if now_secs.saturating_sub(existing.last_requested_at) < LAST_REQUEST_THROTTLE_SECS {
                    return Ok(());
                }
                let replacement = existing.with_last_requested_at(&partition_key, &row_key, now_secs);
                if self
                    .table
                    .replace_entity(&self.names.target_tracking_table, &partition_key, &row_key, &etag, &replacement)
                    .await?
                    == EntityReplace::Replaced
                {
                    return Ok(());
                }
            } else {
                let entity = TrackingEntity::new(&partition_key, &row_key, now_secs, now_secs.saturating_add(refresh_interval_secs));
                if self.table.insert_entity(&self.names.target_tracking_table, &entity).await? == EntityInsert::Created {
                    return Ok(());
                }
            }
        }
        Err(app_err!("target activity changed repeatedly while recording demand"))
    }

    /// Lists active repository targets whose next refresh is due.
    pub async fn list_due_refreshes(&self, now_secs: i64) -> Result<Vec<TargetRefresh>, ohno::AppError> {
        let active_after = now_secs.saturating_sub(ACTIVE_TARGET_WINDOW_SECS);
        let filter = format!(
            "(PartitionKey eq 'git' or PartitionKey eq 'hosting' or PartitionKey eq 'coverage') and last_requested_at ge {active_after}L and next_refresh_at le {now_secs}L"
        );
        let mut targets: Vec<TargetRefresh> = self.table.query_entities(&self.names.target_tracking_table, Some(&filter)).await?;
        for target in &mut targets {
            target.job_kind = cargo_aprz_protocol::decode_storage_key(&target.job_kind)
                .ok_or_else(|| app_err!("stored target tracking PartitionKey is not valid storage encoding"))?;
            target.target_key = cargo_aprz_protocol::decode_storage_key(&target.target_key)
                .ok_or_else(|| app_err!("stored target tracking RowKey is not valid storage encoding"))?;
        }
        Ok(targets)
    }

    /// Reads the shared GitHub quota row.
    pub async fn read_github_quota(&self) -> Result<Option<(i64, i64)>, ohno::AppError> {
        Ok(self
            .read_service_rate_state("github")
            .await?
            .and_then(|state| state.remaining.zip((state.reset_at > 0).then_some(state.reset_at))))
    }

    /// Replaces the shared GitHub quota row.
    pub async fn update_github_quota(&self, remaining: i64, reset_at: i64) -> Result<(), ohno::AppError> {
        self.update_service_rate_state(
            "github",
            ServiceRateState {
                remaining: Some(remaining),
                reset_at,
                cooldown_until: 0,
            },
        )
        .await
    }

    /// Reads one service's shared durable rate state.
    pub async fn read_service_rate_state(&self, service: &str) -> Result<Option<ServiceRateState>, ohno::AppError> {
        Ok(self
            .table
            .get_entity::<ServiceRateEntity>(&self.names.service_rate_table, "shared", service)
            .await?
            .map(|(state, _)| ServiceRateState {
                remaining: state.remaining,
                reset_at: state.reset_at,
                cooldown_until: state.cooldown_until,
            }))
    }

    /// Merges one service's shared durable rate state using bounded `ETag` CAS.
    pub async fn update_service_rate_state(&self, service: &str, state: ServiceRateState) -> Result<(), ohno::AppError> {
        for _ in 0..SERVICE_RATE_CAS_ATTEMPTS {
            if let Some((existing, etag)) = self
                .table
                .get_entity::<ServiceRateEntity>(&self.names.service_rate_table, "shared", service)
                .await?
            {
                let merged = merge_service_rate_state(existing.into_state(), state);
                if self
                    .table
                    .replace_entity(
                        &self.names.service_rate_table,
                        "shared",
                        service,
                        &etag,
                        &ServiceRateEntity::new(service, merged),
                    )
                    .await?
                    == EntityReplace::Replaced
                {
                    return Ok(());
                }
            } else if self
                .table
                .insert_entity(&self.names.service_rate_table, &ServiceRateEntity::new(service, state))
                .await?
                == EntityInsert::Created
            {
                return Ok(());
            }
        }
        Err(app_err!("service rate state changed repeatedly during conditional merge"))
    }

    /// Enqueues one cache-miss job.
    pub async fn enqueue_ondemand(&self, message: &JobMessage) -> Result<(), ohno::AppError> {
        self.enqueue(&self.names.ondemand_queue, message).await
    }

    /// Enqueues one active-repository refresh job.
    pub async fn enqueue_refresh(&self, message: &JobMessage) -> Result<(), ohno::AppError> {
        self.enqueue(&self.names.refresh_queue, message).await
    }

    /// Dequeues on-demand messages while preserving JSON parse failures.
    pub async fn dequeue_ondemand(
        &self,
        max_messages: u8,
        visibility_timeout_secs: u32,
    ) -> Result<Vec<(DequeuedMessage, Result<JobMessage, serde_json::Error>)>, ohno::AppError> {
        self.dequeue(&self.names.ondemand_queue, max_messages, visibility_timeout_secs)
            .await
    }

    /// Dequeues refresh messages while preserving JSON parse failures.
    pub async fn dequeue_refresh(
        &self,
        max_messages: u8,
        visibility_timeout_secs: u32,
    ) -> Result<Vec<(DequeuedMessage, Result<JobMessage, serde_json::Error>)>, ohno::AppError> {
        self.dequeue(&self.names.refresh_queue, max_messages, visibility_timeout_secs).await
    }

    /// Renews one Queue message's visibility lease.
    pub async fn update_job_visibility(
        &self,
        queue: &str,
        message: &DequeuedMessage,
        visibility_timeout_secs: u32,
    ) -> Result<String, ohno::AppError> {
        self.queue
            .update_visibility(queue, &message.message_id, &message.pop_receipt, visibility_timeout_secs)
            .await
    }

    /// Deletes one completed Queue message.
    pub async fn delete_job(&self, queue: &str, message: &DequeuedMessage) -> Result<(), ohno::AppError> {
        self.queue.delete_message(queue, &message.message_id, &message.pop_receipt).await
    }

    /// Copies a failed message verbatim to the poison queue before deleting it.
    pub async fn move_to_poison(&self, source_queue: &str, message: &DequeuedMessage) -> Result<PoisonMessageOutcome, ohno::AppError> {
        self.queue.enqueue(&self.names.poison_queue, &message.message_text, None).await?;
        self.delete_job(source_queue, message).await?;
        Ok(PoisonMessageOutcome::Moved)
    }

    /// Re-enqueues one valid job with a Queue visibility delay.
    pub async fn defer_job(&self, queue: &str, message: &JobMessage, visibility_timeout_secs: u32) -> Result<(), ohno::AppError> {
        self.enqueue_with_visibility(queue, message, Some(visibility_timeout_secs)).await
    }

    async fn enqueue(&self, queue: &str, message: &JobMessage) -> Result<(), ohno::AppError> {
        self.enqueue_with_visibility(queue, message, None).await
    }

    async fn enqueue_with_visibility(
        &self,
        queue: &str,
        message: &JobMessage,
        visibility_timeout_secs: Option<u32>,
    ) -> Result<(), ohno::AppError> {
        self.queue
            .enqueue(queue, &serde_json::to_string(message)?, visibility_timeout_secs)
            .await
    }

    async fn dequeue(
        &self,
        queue: &str,
        max_messages: u8,
        visibility_timeout_secs: u32,
    ) -> Result<Vec<(DequeuedMessage, Result<JobMessage, serde_json::Error>)>, ohno::AppError> {
        let messages = self.queue.dequeue(queue, max_messages, visibility_timeout_secs).await?;
        Ok(messages
            .into_iter()
            .map(|message| {
                let job = serde_json::from_str(&message.message_text);
                (message, job)
            })
            .collect())
    }

    async fn prune_catalog_generations(&self, active_generation_id: &str) -> Result<(), ohno::AppError> {
        let names = self.blob.list_blobs("catalog/").await?;
        let generations: BTreeSet<_> = names
            .iter()
            .filter_map(|name| name.strip_prefix("catalog/")?.split_once('/').map(|(generation, _)| generation))
            .filter(|generation| *generation != active_generation_id && !generation.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        // The strict limit reserves one slot for the active generation and excludes the limit value itself.
        let retained_historical_limit = CATALOG_CONTAINER_GENERATION_LIMIT.saturating_sub(2);
        let remove = generations.len().saturating_sub(retained_historical_limit);
        for generation in generations.into_iter().take(remove) {
            for kind in [
                CatalogBlobKind::Crates,
                CatalogBlobKind::Versions,
                CatalogBlobKind::Repositories,
                CatalogBlobKind::Advisories,
                CatalogBlobKind::Generation,
            ] {
                self.blob.delete_blob(&format!("catalog/{generation}/{kind}")).await?;
            }
        }
        Ok(())
    }
}

fn generation_blob_path(generation_id: &str, kind: CatalogBlobKind) -> String {
    cargo_aprz_protocol::catalog_generation_blob_path(generation_id, kind)
}

#[derive(Debug, Serialize, Deserialize)]
struct ClaimEntity {
    #[serde(rename = "PartitionKey")]
    partition_key: String,
    #[serde(rename = "RowKey")]
    row_key: String,
    #[serde(default, deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    created_at: i64,
    #[serde(default, rename = "created_at@odata.type")]
    created_at_type: String,
    #[serde(deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    claim_expires_at: i64,
    #[serde(rename = "claim_expires_at@odata.type")]
    claim_expires_at_type: String,
    enqueue_token: String,
}

impl ClaimEntity {
    fn new(partition_key: &str, row_key: &str, created_at: i64, claim_expires_at: i64, token: &str) -> Self {
        Self {
            partition_key: partition_key.to_owned(),
            row_key: row_key.to_owned(),
            created_at,
            created_at_type: "Edm.Int64".to_owned(),
            claim_expires_at,
            claim_expires_at_type: "Edm.Int64".to_owned(),
            enqueue_token: token.to_owned(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TrackingEntity {
    #[serde(rename = "PartitionKey")]
    partition_key: String,
    #[serde(rename = "RowKey")]
    row_key: String,
    #[serde(deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    last_requested_at: i64,
    #[serde(rename = "last_requested_at@odata.type")]
    last_requested_at_type: String,
    #[serde(deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    next_refresh_at: i64,
    #[serde(rename = "next_refresh_at@odata.type")]
    next_refresh_at_type: String,
}

impl TrackingEntity {
    fn new(partition_key: &str, row_key: &str, last_requested_at: i64, next_refresh_at: i64) -> Self {
        Self {
            partition_key: partition_key.to_owned(),
            row_key: row_key.to_owned(),
            last_requested_at,
            last_requested_at_type: "Edm.Int64".to_owned(),
            next_refresh_at,
            next_refresh_at_type: "Edm.Int64".to_owned(),
        }
    }

    fn with_last_requested_at(&self, partition_key: &str, row_key: &str, value: i64) -> Self {
        Self::new(partition_key, row_key, value, self.next_refresh_at)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ServiceRateEntity {
    #[serde(rename = "PartitionKey")]
    partition_key: String,
    #[serde(rename = "RowKey")]
    row_key: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_int64",
        serialize_with = "serialize_optional_int64"
    )]
    remaining: Option<i64>,
    #[serde(rename = "remaining@odata.type", skip_serializing_if = "Option::is_none")]
    remaining_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    reset_at: i64,
    #[serde(rename = "reset_at@odata.type")]
    reset_at_type: String,
    #[serde(default, deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    cooldown_until: i64,
    #[serde(rename = "cooldown_until@odata.type")]
    cooldown_until_type: String,
}

impl ServiceRateEntity {
    fn new(service: &str, state: ServiceRateState) -> Self {
        Self {
            partition_key: "shared".to_owned(),
            row_key: service.to_owned(),
            remaining: state.remaining,
            remaining_type: state.remaining.map(|_| "Edm.Int64".to_owned()),
            reset_at: state.reset_at,
            reset_at_type: "Edm.Int64".to_owned(),
            cooldown_until: state.cooldown_until,
            cooldown_until_type: "Edm.Int64".to_owned(),
        }
    }

    fn into_state(self) -> ServiceRateState {
        ServiceRateState {
            remaining: self.remaining,
            reset_at: self.reset_at,
            cooldown_until: self.cooldown_until,
        }
    }
}

fn merge_service_rate_state(existing: ServiceRateState, incoming: ServiceRateState) -> ServiceRateState {
    let remaining = match incoming.reset_at.cmp(&existing.reset_at) {
        Ordering::Greater => incoming.remaining,
        Ordering::Less => existing.remaining,
        Ordering::Equal => match (existing.remaining, incoming.remaining) {
            (Some(existing), Some(incoming)) => Some(existing.min(incoming)),
            (Some(remaining), None) | (None, Some(remaining)) => Some(remaining),
            (None, None) => None,
        },
    };
    ServiceRateState {
        remaining,
        reset_at: existing.reset_at.max(incoming.reset_at),
        cooldown_until: existing.cooldown_until.max(incoming.cooldown_until),
    }
}

fn deserialize_optional_int64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<Integer>::deserialize(deserializer)?.map(Integer::into_i64).transpose()
}

#[expect(clippy::ref_option, reason = "Serde's serialize_with helper contract requires `&Option<T>`")]
fn serialize_optional_int64<S>(value: &Option<i64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_some(&value.map(|value| value.to_string()))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Integer {
    String(String),
    Number(i64),
}

impl Integer {
    fn into_i64<E>(self) -> Result<i64, E>
    where
        E: serde::de::Error,
    {
        match self {
            Self::String(value) => value.parse().map_err(E::custom),
            Self::Number(value) => Ok(value),
        }
    }
}

fn deserialize_int64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    Integer::deserialize(deserializer)?.into_i64()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde's serialize_with helper contract requires a reference to the serialized value"
)]
fn serialize_int64<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&value.to_string())
}

#[cfg(test)]
mod rate_state_tests {
    use super::{ClaimEntity, JobMessage, ServiceRateEntity, merge_service_rate_state};
    use crate::rate_control::ServiceRateState;

    #[test]
    fn legacy_job_message_defaults_correlation_id() {
        let job: JobMessage = serde_json::from_str(r#"{"job_kind":"docs","target_key":"fixture@1.0.0","enqueued_at":123}"#)
            .expect("legacy queue JSON parses");

        assert_eq!(job.correlation_id, "");
    }

    #[test]
    fn legacy_claim_defaults_missing_creation_metadata() {
        let claim: ClaimEntity = serde_json::from_str(
            r#"{"PartitionKey":"hosting","RowKey":"repo","claim_expires_at":"200","claim_expires_at@odata.type":"Edm.Int64","enqueue_token":"token"}"#,
        )
        .expect("legacy claim JSON parses");

        assert_eq!(claim.created_at, 0);
        assert_eq!(claim.created_at_type, "");
    }

    #[test]
    fn service_rate_merge_preserves_conservative_same_window_state() {
        let merged = merge_service_rate_state(
            ServiceRateState {
                remaining: Some(12),
                reset_at: 2_000,
                cooldown_until: 1_200,
            },
            ServiceRateState {
                remaining: Some(7),
                reset_at: 2_000,
                cooldown_until: 1_500,
            },
        );
        assert_eq!(
            merged,
            ServiceRateState {
                remaining: Some(7),
                reset_at: 2_000,
                cooldown_until: 1_500,
            }
        );

        let merged = merge_service_rate_state(
            ServiceRateState {
                remaining: Some(3),
                reset_at: 2_000,
                cooldown_until: 1_500,
            },
            ServiceRateState {
                remaining: Some(80),
                reset_at: 3_000,
                cooldown_until: 1_200,
            },
        );
        assert_eq!(
            merged,
            ServiceRateState {
                remaining: Some(80),
                reset_at: 3_000,
                cooldown_until: 1_500,
            }
        );
    }

    #[test]
    fn serializes_optional_rate_state_as_storage_int64_fields() {
        let entity = ServiceRateEntity::new(
            "codecov",
            ServiceRateState {
                remaining: Some(9),
                reset_at: 2_000,
                cooldown_until: 0,
            },
        );

        let value = serde_json::to_value(entity).expect("rate state serializes");

        assert_eq!(value["PartitionKey"], "shared");
        assert_eq!(value["RowKey"], "codecov");
        assert_eq!(value["remaining"], "9");
        assert_eq!(value["remaining@odata.type"], "Edm.Int64");
        assert_eq!(value["reset_at"], "2000");
        assert_eq!(value["cooldown_until"], "0");
        assert_eq!(value["cooldown_until@odata.type"], "Edm.Int64");
    }
}
