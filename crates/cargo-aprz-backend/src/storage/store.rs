// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeSet;

use cargo_aprz_protocol::{ArtifactEnvelope, CatalogBlobKind, catalog_manifest_blob_path, encode_storage_key};
use ohno::app_err;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::storage::auth::StorageAuth;
use crate::storage::blob::BlobClient;
use crate::storage::endpoints::StorageEndpoints;
use crate::storage::queue::{DequeuedMessage, QueueClient};
use crate::storage::table::{EntityInsert, EntityReplace, TableClient};

/// The active generation plus retained historical generations stay below this limit.
const CATALOG_CONTAINER_GENERATION_LIMIT: usize = 10;
const LAST_REQUEST_THROTTLE_SECS: i64 = 24 * 60 * 60;
const ACTIVE_TARGET_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;

const TARGET_TRACKING_TABLE: &str = "TargetTracking";
const JOB_CLAIMS_TABLE: &str = "JobClaims";
const GITHUB_QUOTA_TABLE: &str = "GithubQuota";
const ONDEMAND_QUEUE: &str = "jobs-ondemand";
const REFRESH_QUEUE: &str = "jobs-refresh";
const POISON_QUEUE: &str = "jobs-poison";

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

/// A compact queue command for one independently collected target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobMessage {
    /// Artifact class that selects the worker implementation.
    pub job_kind: String,
    /// Canonical storage identity of the requested target.
    pub target_key: String,
    /// Unix timestamp at which the queue message was created.
    pub enqueued_at: i64,
}

/// Result of attempting to create or take over an expiring Claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// The caller owns a new or renewed Claim.
    Acquired,
    /// Another caller still owns the Claim.
    Rejected,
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
}

impl FactStore {
    /// Creates the domain store for a validated endpoint and authentication mode.
    #[must_use]
    pub fn new(endpoints: StorageEndpoints, auth: StorageAuth, container: impl Into<String>) -> Self {
        let container = container.into();
        Self {
            blob: BlobClient::new(endpoints.clone(), auth.clone(), container),
            table: TableClient::new(endpoints.clone(), auth.clone()),
            queue: QueueClient::new(endpoints, auth),
        }
    }

    /// Creates all Blob, Table, and Queue resources used by the backend.
    pub async fn ensure_schema(&self) -> Result<(), ohno::AppError> {
        self.blob.ensure_container().await?;
        self.table.ensure_table(TARGET_TRACKING_TABLE).await?;
        self.table.ensure_table(JOB_CLAIMS_TABLE).await?;
        self.table.ensure_table(GITHUB_QUOTA_TABLE).await?;
        self.queue.ensure_queue(ONDEMAND_QUEUE).await?;
        self.queue.ensure_queue(REFRESH_QUEUE).await?;
        self.queue.ensure_queue(POISON_QUEUE).await?;
        Ok(())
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
            _ = self
                .blob
                .put_blob_if_absent(&generation_blob_path(generation_id, kind), body)
                .await?;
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
        let claim = ClaimEntity::new(&partition_key, &row_key, now_secs.saturating_add(ttl_secs), token);
        if let Some((existing, etag)) = self
            .table
            .get_entity::<ClaimEntity>(JOB_CLAIMS_TABLE, &partition_key, &row_key)
            .await?
        {
            if existing.claim_expires_at > now_secs {
                return Ok(ClaimOutcome::Rejected);
            }
            return match self
                .table
                .replace_entity(JOB_CLAIMS_TABLE, &partition_key, &row_key, &etag, &claim)
                .await?
            {
                EntityReplace::Replaced => Ok(ClaimOutcome::Acquired),
                EntityReplace::PreconditionFailed => Ok(ClaimOutcome::Rejected),
            };
        }
        match self.table.insert_entity(JOB_CLAIMS_TABLE, &claim).await? {
            EntityInsert::Created => Ok(ClaimOutcome::Acquired),
            EntityInsert::Conflict => Ok(ClaimOutcome::Rejected),
        }
    }

    /// Releases a Claim when the caller still owns its token.
    pub async fn release_claim(&self, kind: &str, target_key: &str, token: &str) -> Result<(), ohno::AppError> {
        let partition_key = encode_storage_key(kind);
        let row_key = encode_storage_key(target_key);
        let Some((claim, etag)) = self
            .table
            .get_entity::<ClaimEntity>(JOB_CLAIMS_TABLE, &partition_key, &row_key)
            .await?
        else {
            return Ok(());
        };
        if claim.enqueue_token != token {
            return Ok(());
        }
        self.table
            .delete_entity_if_match(JOB_CLAIMS_TABLE, &partition_key, &row_key, &etag)
            .await
    }

    /// Moves an existing repository tracking row to its next refresh time.
    pub async fn advance_target_refresh(&self, kind: &str, target_key: &str, next_refresh_at: i64) -> Result<(), ohno::AppError> {
        let partition_key = encode_storage_key(kind);
        let row_key = encode_storage_key(target_key);
        for _ in 0..2 {
            let Some((existing, etag)) = self
                .table
                .get_entity::<TrackingEntity>(TARGET_TRACKING_TABLE, &partition_key, &row_key)
                .await?
            else {
                return Ok(());
            };
            let replacement = TrackingEntity::new(&partition_key, &row_key, existing.last_requested_at, next_refresh_at);
            if self
                .table
                .replace_entity(TARGET_TRACKING_TABLE, &partition_key, &row_key, &etag, &replacement)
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
                .get_entity::<TrackingEntity>(TARGET_TRACKING_TABLE, &partition_key, &row_key)
                .await?
            {
                if now_secs.saturating_sub(existing.last_requested_at) < LAST_REQUEST_THROTTLE_SECS {
                    return Ok(());
                }
                let replacement = existing.with_last_requested_at(&partition_key, &row_key, now_secs);
                if self
                    .table
                    .replace_entity(TARGET_TRACKING_TABLE, &partition_key, &row_key, &etag, &replacement)
                    .await?
                    == EntityReplace::Replaced
                {
                    return Ok(());
                }
            } else {
                let entity = TrackingEntity::new(&partition_key, &row_key, now_secs, now_secs.saturating_add(refresh_interval_secs));
                if self.table.insert_entity(TARGET_TRACKING_TABLE, &entity).await? == EntityInsert::Created {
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
        let mut targets: Vec<TargetRefresh> = self.table.query_entities(TARGET_TRACKING_TABLE, Some(&filter)).await?;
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
            .table
            .get_entity::<QuotaEntity>(GITHUB_QUOTA_TABLE, "shared", "github")
            .await?
            .map(|(quota, _)| (quota.remaining, quota.reset_at)))
    }

    /// Replaces the shared GitHub quota row.
    pub async fn update_github_quota(&self, remaining: i64, reset_at: i64) -> Result<(), ohno::AppError> {
        self.table
            .upsert_entity(GITHUB_QUOTA_TABLE, "shared", "github", &QuotaEntity::new(remaining, reset_at))
            .await
    }

    /// Enqueues one cache-miss job.
    pub async fn enqueue_ondemand(&self, message: &JobMessage) -> Result<(), ohno::AppError> {
        self.enqueue(ONDEMAND_QUEUE, message).await
    }

    /// Enqueues one active-repository refresh job.
    pub async fn enqueue_refresh(&self, message: &JobMessage) -> Result<(), ohno::AppError> {
        self.enqueue(REFRESH_QUEUE, message).await
    }

    /// Dequeues on-demand messages while preserving JSON parse failures.
    pub async fn dequeue_ondemand(
        &self,
        max_messages: u8,
        visibility_timeout_secs: u32,
    ) -> Result<Vec<(DequeuedMessage, Result<JobMessage, serde_json::Error>)>, ohno::AppError> {
        self.dequeue(ONDEMAND_QUEUE, max_messages, visibility_timeout_secs).await
    }

    /// Dequeues refresh messages while preserving JSON parse failures.
    pub async fn dequeue_refresh(
        &self,
        max_messages: u8,
        visibility_timeout_secs: u32,
    ) -> Result<Vec<(DequeuedMessage, Result<JobMessage, serde_json::Error>)>, ohno::AppError> {
        self.dequeue(REFRESH_QUEUE, max_messages, visibility_timeout_secs).await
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
        self.queue.enqueue(POISON_QUEUE, &message.message_text, None).await?;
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
    #[serde(deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    claim_expires_at: i64,
    #[serde(rename = "claim_expires_at@odata.type")]
    claim_expires_at_type: String,
    enqueue_token: String,
}

impl ClaimEntity {
    fn new(partition_key: &str, row_key: &str, claim_expires_at: i64, token: &str) -> Self {
        Self {
            partition_key: partition_key.to_owned(),
            row_key: row_key.to_owned(),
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
struct QuotaEntity {
    #[serde(rename = "PartitionKey")]
    partition_key: String,
    #[serde(rename = "RowKey")]
    row_key: String,
    #[serde(deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    remaining: i64,
    #[serde(rename = "remaining@odata.type")]
    remaining_type: String,
    #[serde(deserialize_with = "deserialize_int64", serialize_with = "serialize_int64")]
    reset_at: i64,
    #[serde(rename = "reset_at@odata.type")]
    reset_at_type: String,
}

impl QuotaEntity {
    fn new(remaining: i64, reset_at: i64) -> Self {
        Self {
            partition_key: "shared".to_owned(),
            row_key: "github".to_owned(),
            remaining,
            remaining_type: "Edm.Int64".to_owned(),
            reset_at,
            reset_at_type: "Edm.Int64".to_owned(),
        }
    }
}

fn deserialize_int64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Integer {
        String(String),
        Number(i64),
    }
    match Integer::deserialize(deserializer)? {
        Integer::String(value) => value.parse().map_err(serde::de::Error::custom),
        Integer::Number(value) => Ok(value),
    }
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
