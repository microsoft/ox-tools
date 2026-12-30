// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeSet;
use std::process;
use std::sync::Arc;

use cargo_aprz_backend::storage::{
    BlobClient, CatalogGenerationBlobs, ClaimOutcome, EntraTokenProvider, FactStore, JobMessage, PoisonMessageOutcome, QueueClient,
    StorageAuth, StorageEndpoints, StorageNames, TableClient, TokenProvider,
};
use cargo_aprz_protocol::{ArtifactEnvelope, CatalogBlobKind};
use jiff::Timestamp;
use ohno::app_err;
use serde::{Deserialize, Serialize};

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "real Azure Storage is unsupported by Miri")]
async fn real_azure_storage_contracts() {
    if std::env::var("ENABLE_AZURE_TESTS").as_deref() != Ok("1") {
        return;
    }

    let account = std::env::var("APRZ_VALIDATION_STORAGE_ACCOUNT")
        .expect("ENABLE_AZURE_TESTS=1 requires APRZ_VALIDATION_STORAGE_ACCOUNT to name the validation Storage account");
    assert!(
        !account.is_empty(),
        "ENABLE_AZURE_TESTS=1 requires APRZ_VALIDATION_STORAGE_ACCOUNT to be nonempty"
    );

    let names = StorageNames::isolated(&unique_suffix()).expect("generated isolation suffix is valid");
    let provider = EntraTokenProvider::new();
    let store = FactStore::with_names(
        StorageEndpoints::azure(&account).expect("validation Storage account produces valid service endpoints"),
        StorageAuth::Bearer(Arc::new(provider.clone())),
        names.clone(),
    );

    let test_result = async {
        provider.token().await?;
        store.ensure_schema().await?;
        exercise_contracts(&account, &store, &names, 1_900_000_000).await
    }
    .await;
    let cleanup_result = store.delete_schema().await;

    if let Err(error) = test_result {
        if let Err(cleanup_error) = cleanup_result {
            panic!("real Azure Storage contracts failed: {error}; cleanup also failed: {cleanup_error}");
        }
        panic!("real Azure Storage contracts failed: {error}");
    }
    cleanup_result.expect("isolated Azure Storage resources clean up");
}

/// Runs the real Storage service contracts after schema setup succeeds.
async fn exercise_contracts(account: &str, store: &FactStore, names: &StorageNames, now: i64) -> Result<(), ohno::AppError> {
    let endpoints = StorageEndpoints::azure(account)?;
    let auth = StorageAuth::Bearer(Arc::new(EntraTokenProvider::new()));
    let blob = BlobClient::new(endpoints.clone(), auth.clone(), names.container());
    let table = TableClient::new(endpoints.clone(), auth.clone());
    let queue = QueueClient::new(endpoints, auth);

    verify_blob_conditionals(store, &blob).await?;
    verify_table_contracts(store, &table, names, now).await?;
    verify_queue_contracts(store, &queue, names).await?;
    verify_catalog_contracts(store, &blob).await?;
    verify_artifact_contracts(store).await
}

/// Verifies Blob create-once and `ETag` compare-and-swap semantics.
async fn verify_blob_conditionals(store: &FactStore, blob: &BlobClient) -> Result<(), ohno::AppError> {
    let path = "validation/blob-conditions";
    check(
        blob.put_blob_if_absent(path, b"first".as_slice()).await?,
        "initial Blob create succeeds",
    )?;
    check(
        !blob.put_blob_if_absent(path, b"duplicate".as_slice()).await?,
        "If-None-Match prevents a duplicate Blob write",
    )?;

    let (body, original_etag) = required(
        blob.get_blob_with_etag(path).await?,
        "conditional Blob write has a round-trippable ETag",
    )?;
    check(body.as_ref() == b"first", "Blob body survives conditional create")?;
    check(
        blob.put_blob_if_match(path, &original_etag, b"second".as_slice()).await?,
        "matching Blob ETag permits replacement",
    )?;
    check(
        !blob.put_blob_if_match(path, &original_etag, b"stale".as_slice()).await?,
        "stale Blob ETag fails with a precondition result",
    )?;
    check(
        store
            .write_artifact_if_absent("validation/fact-store-blob", &artifact("initial"))
            .await?,
        "FactStore uses the configured Blob container",
    )?;

    let temporary = tempfile::tempdir()?;
    let source = temporary.path().join("source.bin");
    let destination = temporary.path().join("destination.bin");
    let body = (0..8 * 1024 * 1024 + 37)
        .map(|index| u8::try_from(index % 251).expect("remainder fits in u8"))
        .collect::<Vec<_>>();
    std::fs::write(&source, &body)?;
    check(
        blob.put_blob_file_if_absent("validation/multi-block", &source).await?,
        "file-backed Blob upload stages multiple blocks",
    )?;
    check(
        !blob.put_blob_file_if_absent("validation/multi-block", &source).await?,
        "file-backed Blob upload preserves If-None-Match conflicts",
    )?;
    check(
        blob.download_blob_to_file("validation/multi-block", &destination).await?,
        "file-backed Blob download finds the uploaded blob",
    )?;
    check(std::fs::read(&destination)? == body, "file-backed Blob download preserves bytes")
}

/// Verifies Table Int64 filters, conditional Claim release, merge, and upsert.
async fn verify_table_contracts(store: &FactStore, table: &TableClient, names: &StorageNames, now: i64) -> Result<(), ohno::AppError> {
    let entity = ProbeEntity {
        partition_key: "validation".to_owned(),
        row_key: "merge".to_owned(),
        stable: "retained".to_owned(),
        changing: "initial".to_owned(),
    };
    table
        .upsert_entity(names.github_quota_table(), "validation", "merge", &entity)
        .await?;
    table
        .merge_entity(
            names.github_quota_table(),
            "validation",
            "merge",
            &MergeProbe {
                changing: "merged".to_owned(),
            },
        )
        .await?;
    let (merged, _) = required(
        table
            .get_entity::<ProbeEntity>(names.github_quota_table(), "validation", "merge")
            .await?,
        "merged Table entity exists",
    )?;
    check(merged.stable == "retained", "Table MERGE preserves unspecified properties")?;
    check(merged.changing == "merged", "Table MERGE updates supplied properties")?;

    store
        .record_target_activity("hosting", "github.com/example/azure-validation", now, 10)
        .await?;
    let due = store.list_due_refreshes(now + 10).await?;
    check(
        due.iter()
            .any(|target| target.job_kind == "hosting" && target.target_key == "github.com/example/azure-validation"),
        "OData Int64 L-suffix query selects the due target",
    )?;
    check(
        store
            .try_acquire_claim("hosting", "github.com/example/azure-validation", now, 60, "owner")
            .await?
            == ClaimOutcome::Acquired { created_at: now },
        "Table Claim insert acquires the owner",
    )?;
    check(
        store
            .try_acquire_claim("hosting", "github.com/example/azure-validation", now + 1, 60, "contender")
            .await?
            == ClaimOutcome::Rejected { created_at: now },
        "active Table Claim rejects another owner",
    )?;
    store
        .release_claim("hosting", "github.com/example/azure-validation", "expired-owner")
        .await?;
    check(
        store
            .try_acquire_claim("hosting", "github.com/example/azure-validation", now + 1, 60, "contender")
            .await?
            == ClaimOutcome::Rejected { created_at: now },
        "If-Match Claim release ignores a mismatched enqueue token",
    )?;
    store
        .release_claim("hosting", "github.com/example/azure-validation", "owner")
        .await?;
    check(
        store
            .try_acquire_claim("hosting", "github.com/example/azure-validation", now + 1, 60, "contender")
            .await?
            == ClaimOutcome::Acquired { created_at: now + 1 },
        "If-Match Claim release permits reacquisition",
    )
}

/// Verifies Queue visibility, batch dequeue, pop-receipt use, and poison routing.
async fn verify_queue_contracts(store: &FactStore, queue: &QueueClient, names: &StorageNames) -> Result<(), ohno::AppError> {
    queue.enqueue(names.ondemand_queue(), "temporarily hidden", Some(30)).await?;
    check(
        store.dequeue_ondemand(32, 30).await?.is_empty(),
        "visibilitytimeout keeps a newly enqueued message hidden",
    )?;

    let job = JobMessage {
        job_kind: "hosting".to_owned(),
        target_key: "github.com/example/azure-validation".to_owned(),
        enqueued_at: 1_900_000_000,
        correlation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
    };
    store.enqueue_ondemand(&job).await?;
    let (mut message, decoded) = required(
        store.dequeue_ondemand(32, 30).await?.into_iter().next(),
        "Queue batch dequeue returns a visible job",
    )?;
    check(decoded? == job, "Queue message JSON round-trips")?;
    message.pop_receipt = store.update_job_visibility(names.ondemand_queue(), &message, 60).await?;
    check(
        store.dequeue_ondemand(32, 1).await?.is_empty(),
        "renewed Queue visibility prevents an early redelivery",
    )?;
    check(
        store.move_to_poison(names.ondemand_queue(), &message).await? == PoisonMessageOutcome::Moved,
        "Queue poison move completes copy and source deletion",
    )?;
    let poison = required(
        queue.dequeue(names.poison_queue(), 32, 30).await?.into_iter().next(),
        "poison Queue receives the failed message",
    )?;
    check(
        poison.message_text == serde_json::to_string(&job)?,
        "poison Queue preserves the payload",
    )?;
    queue
        .delete_message(names.poison_queue(), &poison.message_id, &poison.pop_receipt)
        .await
}

/// Verifies atomic catalog pointer advancement and active-generation protection.
async fn verify_catalog_contracts(store: &FactStore, blob: &BlobClient) -> Result<(), ohno::AppError> {
    for generation_number in 1..=9 {
        let generation_id = format!("g{generation_number}");
        store
            .publish_catalog_generation(&generation_id, generation_number, generation(&generation_id))
            .await?;
    }
    store.publish_catalog_generation("g0", 10, generation("g0")).await?;

    let manifest = required(store.read_active_manifest().await?, "catalog manifest exists")?;
    check(manifest.generation_id == "g0", "catalog pointer flips to the newest publication")?;
    check(
        store.read_generation_blob("g0", CatalogBlobKind::Crates).await?.is_some(),
        "catalog pruning protects the active generation even when its identifier sorts first",
    )?;

    let generations: BTreeSet<_> = blob
        .list_blobs("catalog/")
        .await?
        .iter()
        .filter_map(|name| name.split('/').nth(1).map(ToOwned::to_owned))
        .collect();
    check(generations.len() == 9, "catalog pruning retains fewer than ten generations")
}

/// Verifies `FactStore` artifact envelopes and conditional `ETag` updates.
async fn verify_artifact_contracts(store: &FactStore) -> Result<(), ohno::AppError> {
    let path = "worker-artifacts/validation/example.json";
    let first = artifact("first");
    store.write_artifact(path, &first).await?;
    let (read, etag) = required(store.read_artifact_with_etag(path).await?, "artifact reads with ETag")?;
    check(read == first, "FactStore reads the written artifact envelope")?;
    let replacement = artifact("replacement");
    check(
        store.write_artifact_if_match(path, &etag, &replacement).await?,
        "FactStore replaces an artifact with a matching ETag",
    )?;
    check(
        store.read_artifact(path).await? == Some(replacement),
        "FactStore reads the replacement artifact",
    )
}

/// Produces the test payload for one catalog generation.
fn generation(label: &str) -> CatalogGenerationBlobs {
    CatalogGenerationBlobs {
        crates: format!("{label}-crates").into_bytes(),
        versions: format!("{label}-versions").into_bytes(),
        repositories: format!("{label}-repos").into_bytes(),
        advisories: format!("{label}-advisories").into_bytes(),
        generation: format!("{label}-generation").into_bytes(),
    }
}

/// Produces a ready artifact used by the validation contract.
fn artifact(value: &str) -> ArtifactEnvelope<ProbeArtifact> {
    ArtifactEnvelope::ready(1_900_000_000, ProbeArtifact { value: value.to_owned() })
}

/// Generates a short lowercase alphanumeric suffix for one test run.
fn unique_suffix() -> String {
    let timestamp = Timestamp::now();
    let nonce = blake3::hash(
        format!(
            "{timestamp}:{}:{}",
            process::id(),
            std::env::var("GITHUB_RUN_ID").unwrap_or_default()
        )
        .as_bytes(),
    )
    .to_hex();
    format!("t{}{}", timestamp.as_second(), &nonce.as_str()[..12])
}

/// Converts a failed contract condition into a test error.
fn check(condition: bool, message: &str) -> Result<(), ohno::AppError> {
    if condition { Ok(()) } else { Err(app_err!("{message}")) }
}

/// Requires an optional observation while keeping cleanup reachable.
fn required<T>(value: Option<T>, message: &str) -> Result<T, ohno::AppError> {
    value.ok_or_else(|| app_err!("{message}"))
}

/// Table entity used to distinguish merge-preserved and merge-updated fields.
#[derive(Debug, Serialize, Deserialize)]
struct ProbeEntity {
    #[serde(rename = "PartitionKey")]
    partition_key: String,
    #[serde(rename = "RowKey")]
    row_key: String,
    stable: String,
    changing: String,
}

/// Partial Table entity submitted through the merge endpoint.
#[derive(Debug, Serialize)]
struct MergeProbe {
    changing: String,
}

/// Worker artifact body used to validate `FactStore` Blob round trips.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProbeArtifact {
    value: String,
}
