// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_aprz_protocol::RepoSpec;
use jiff::Timestamp;
use observed::enrichment::EnrichFutureExt;
use url::Url;

use crate::config::RefreshSweepOptions;
use crate::ingest::CatalogIndex;
use crate::storage::{ClaimOutcome, FactStore, JobMessage, fact_store_from_options};
use crate::telemetry::{CorrelationContext, Operation, emit_operation, new_correlation_id, sink};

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
    let log_sink = sink();
    let correlation_id = new_correlation_id();
    let result = async {
        emit_operation(
            &log_sink,
            Operation {
                operation: "run-refresh-sweep started",
                outcome: "started",
                ..Operation::default()
            },
            false,
        );
        run_refresh_sweep(store, max_jobs, now_secs, &log_sink, &correlation_id).await
    }
    .enrich(
        &log_sink,
        CorrelationContext {
            correlation_id: correlation_id.clone(),
        },
    )
    .await;
    if let Err(error) = &result {
        let message = error.to_string();
        emit_operation(
            &log_sink,
            Operation {
                operation: "run-refresh-sweep failed",
                outcome: "failed",
                error_kind: Some("refresh_sweep"),
                error: Some(&message),
                ..Operation::default()
            },
            true,
        );
    }
    result
}

async fn run_refresh_sweep(
    store: &FactStore,
    max_jobs: usize,
    now_secs: i64,
    log_sink: &observed::Sink,
    correlation_id: &str,
) -> Result<(), ohno::AppError> {
    let Some(index) = CatalogIndex::load_active_repositories(store).await? else {
        emit_operation(
            log_sink,
            Operation {
                operation: "run-refresh-sweep finished",
                outcome: "completed",
                ..Operation::default()
            },
            false,
        );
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
        if matches!(
            store
                .try_acquire_claim(&target.job_kind, &target_key, now_secs, CLAIM_TTL_SECS, &token)
                .await?,
            ClaimOutcome::Rejected { .. }
        ) {
            continue;
        }
        store
            .enqueue_refresh(&JobMessage {
                job_kind: target.job_kind,
                target_key,
                enqueued_at: now_secs,
                correlation_id: correlation_id.to_owned(),
            })
            .await?;
        enqueued += 1;
    }
    emit_operation(
        log_sink,
        Operation {
            operation: "run-refresh-sweep finished",
            outcome: "completed",
            ..Operation::default()
        },
        false,
    );
    Ok(())
}
