// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_aprz_protocol::RepoSpec;
use jiff::Timestamp;
use url::Url;

use crate::config::RefreshSweepOptions;
use crate::ingest::CatalogIndex;
use crate::storage::{ClaimOutcome, FactStore, JobMessage, fact_store_from_options};

// A refresh claim may cover queue latency and the worker's normal collection window.
const CLAIM_TTL_SECS: i64 = 60 * 60;

/// Scans active repository demand and enqueues due refresh jobs.
pub(crate) async fn run(options: &RefreshSweepOptions) -> Result<(), ohno::AppError> {
    let store = fact_store_from_options(&options.storage)?;
    store.ensure_schema().await?;
    run_with_store(&store, options.max_jobs.get(), Timestamp::now().as_second()).await
}

/// Runs one deterministic refresh scan for integration tests and schedulers.
///
/// # Errors
///
/// Returns an error when Catalog, Claim, Tracking, or Queue access fails.
pub async fn run_with_store(store: &FactStore, max_jobs: usize, now_secs: i64) -> Result<(), ohno::AppError> {
    tracing::info!("run-refresh-sweep started");
    let Some(index) = CatalogIndex::load_active_repositories(store).await? else {
        tracing::info!(enqueued = 0, "run-refresh-sweep finished");
        return Ok(());
    };
    let mut enqueued = 0;
    for target in store.list_due_refreshes(now_secs).await? {
        if enqueued >= max_jobs {
            break;
        }
        if !matches!(target.job_kind.as_str(), "git" | "hosting" | "coverage") {
            continue;
        }
        let Ok(url) = Url::parse(&target.target_key) else {
            continue;
        };
        let Ok(requested) = RepoSpec::parse(&url) else {
            continue;
        };
        let Some(authorized) = index.authorize_repo(&requested) else {
            continue;
        };
        let target_key = authorized.to_string();
        let token = blake3::hash(format!("refresh:{}:{target_key}:{now_secs}", target.job_kind).as_bytes())
            .to_hex()
            .to_string();
        if store
            .try_acquire_claim(&target.job_kind, &target_key, now_secs, CLAIM_TTL_SECS, &token)
            .await?
            == ClaimOutcome::Rejected
        {
            continue;
        }
        store
            .enqueue_refresh(&JobMessage {
                job_kind: target.job_kind,
                target_key,
                enqueued_at: now_secs,
            })
            .await?;
        enqueued += 1;
    }
    tracing::info!(enqueued, "run-refresh-sweep finished");
    Ok(())
}
