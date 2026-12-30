// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZeroUsize;
use core::time::Duration;

use cargo_aprz_protocol::{ArtifactEnvelope, ArtifactKind, HostingPayload, RepoSpec, artifact_blob_path};
use futures_util::{StreamExt as _, stream};
use observed::enrichment::EnrichFutureExt;
use ohno::app_err;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::config::{WorkerKind, WorkerOptions};
use crate::rate_control::{TrafficClass, UpstreamOutcome};
use crate::storage::{DequeuedMessage, FactStore, JobMessage, fact_store_from_options};
use crate::telemetry::{CorrelationContext, JobContext, Operation, emit_operation, new_correlation_id, sink};
use crate::workers::providers::{ProviderClient, ProviderConfig};

const VISIBILITY_TIMEOUT_SECS: u32 = 20 * 60;
const POISON_THRESHOLD: u32 = 5;
const UNAVAILABLE_TTL_SECS: i64 = 60 * 60;
const REFRESH_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;
const MAX_QUEUE_DEQUEUE_BATCH: usize = 32;
// A short retry gives another worker kind a chance to claim the job without poisoning it.
const UNSELECTED_JOB_DELAY_SECS: u32 = 1;

/// Runs the queue Worker until the operating system requests shutdown.
///
/// # Errors
///
/// Returns an error when Storage setup or one complete message operation fails.
pub async fn run(options: &WorkerOptions) -> Result<(), ohno::AppError> {
    let store = fact_store_from_options(&options.storage)?;
    store.ensure_schema().await?;
    let dispatcher = Dispatcher::new(
        store,
        ProviderConfig::from_worker_options(options),
        options.worker_kinds.clone(),
        options.concurrency,
        options.ondemand_reserve.get(),
        options.github_quota_reserve,
    );
    emit_operation(
        &sink(),
        Operation {
            operation: "run-worker started",
            outcome: "started",
            ..Operation::default()
        },
        false,
    );
    loop {
        tokio::select! {
            _ = shutdown_signal() => return Ok(()),
            result = dispatcher.process_once(Timestamp::now_secs()) => {
                if result?.processed == 0 {
                    tokio::time::sleep(core::time::Duration::from_secs(1)).await;
                }
            }
        }
    }
}

/// Queue runtime configuration and provider transport for bounded Worker runs.
#[derive(Clone, Debug)]
pub struct Dispatcher {
    store: FactStore,
    providers: ProviderConfig,
    client: ProviderClient,
    worker_kinds: Vec<WorkerKind>,
    concurrency: usize,
    ondemand_reserve: usize,
}

impl Dispatcher {
    /// Creates one Worker dispatcher using independent provider endpoints.
    #[must_use]
    pub fn new(
        store: FactStore,
        providers: ProviderConfig,
        worker_kinds: Vec<WorkerKind>,
        concurrency: NonZeroUsize,
        ondemand_reserve: usize,
        _github_quota_reserve: i64,
    ) -> Self {
        let concurrency = concurrency.get();
        let client = ProviderClient::with_store(store.clone());
        Self {
            store,
            providers,
            client,
            worker_kinds,
            concurrency,
            ondemand_reserve: ondemand_reserve.min(concurrency),
        }
    }

    /// Processes one bounded queue batch.
    ///
    /// # Errors
    ///
    /// Returns an error when Queue, Table, Blob, or provider state cannot be persisted.
    pub async fn process_once(&self, now_secs: i64) -> Result<ProcessReport, ohno::AppError> {
        let ondemand_limit = self.ondemand_reserve.min(MAX_QUEUE_DEQUEUE_BATCH);
        let refresh_limit = self.concurrency.saturating_sub(self.ondemand_reserve).min(MAX_QUEUE_DEQUEUE_BATCH);

        if self.concurrency == 1 && self.ondemand_reserve == 1 {
            let ondemand = self
                .process_queue_batch(self.store.names().ondemand_queue(), ondemand_limit, now_secs)
                .await?;
            if ondemand.processed > 0 {
                return Ok(ondemand);
            }
            // A fully reserved on-demand slot would otherwise starve refresh forever when it has no jobs.
            return self.process_queue_batch(self.store.names().refresh_queue(), 1, now_secs).await;
        }

        let (ondemand, refresh) = tokio::join!(
            self.process_queue_batch(self.store.names().ondemand_queue(), ondemand_limit, now_secs),
            self.process_queue_batch(self.store.names().refresh_queue(), refresh_limit, now_secs)
        );
        let ondemand = ondemand?;
        let refresh = refresh?;
        Ok(ProcessReport {
            processed: ondemand.processed.saturating_add(refresh.processed),
            paused: ondemand.paused.saturating_add(refresh.paused),
        })
    }

    async fn process_queue_batch(&self, queue: &str, max_messages: usize, now_secs: i64) -> Result<ProcessReport, ohno::AppError> {
        if max_messages == 0 {
            return Ok(ProcessReport { processed: 0, paused: 0 });
        }
        // Azure Queue Storage caps a single `numofmessages` dequeue request at 32.
        let max_messages =
            u8::try_from(max_messages.min(MAX_QUEUE_DEQUEUE_BATCH)).expect("the Azure Queue batch limit is representable by u8");
        let messages = if queue == self.store.names().ondemand_queue() {
            self.store.dequeue_ondemand(max_messages, VISIBILITY_TIMEOUT_SECS).await?
        } else {
            self.store.dequeue_refresh(max_messages, VISIBILITY_TIMEOUT_SECS).await?
        };
        let mut results = stream::iter(messages)
            .map(|(message, job)| self.handle_dequeued(queue, message, job, now_secs))
            .buffer_unordered(max_messages as usize);
        let mut report = ProcessReport { processed: 0, paused: 0 };
        while let Some(result) = results.next().await {
            let result = result?;
            report.processed = report.processed.saturating_add(result.processed);
            report.paused = report.paused.saturating_add(result.paused);
        }
        Ok(report)
    }

    async fn defer_dequeued(
        &self,
        queue: &str,
        message: &DequeuedMessage,
        job: &JobMessage,
        visibility_timeout_secs: u32,
    ) -> Result<(), ohno::AppError> {
        self.store.defer_job(queue, job, visibility_timeout_secs).await?;
        self.store.delete_job(queue, message).await
    }

    async fn handle_dequeued(
        &self,
        queue: &str,
        message: DequeuedMessage,
        job: Result<JobMessage, serde_json::Error>,
        now_secs: i64,
    ) -> Result<ProcessReport, ohno::AppError> {
        let Ok(mut job) = job else {
            emit_operation(
                &sink(),
                Operation {
                    operation: "invalid worker job moved to poison",
                    outcome: "poisoned",
                    error_kind: Some("invalid_job"),
                    error: Some("queue message failed JobMessage deserialization"),
                    ..Operation::default()
                },
                true,
            );
            self.store.move_to_poison(queue, &message).await?;
            return Ok(ProcessReport { processed: 1, paused: 0 });
        };
        if job.correlation_id.is_empty() {
            job.correlation_id = new_correlation_id();
        }
        let log_sink = sink();
        async {
            if validate_job(&job).is_err() {
                emit_operation(
                    &log_sink,
                    Operation {
                        operation: "invalid worker job moved to poison",
                        outcome: "poisoned",
                        error_kind: Some("invalid_job"),
                        error: Some("JobMessage validation failed"),
                        ..Operation::default()
                    },
                    true,
                );
                self.store.move_to_poison(queue, &message).await?;
                return Ok(ProcessReport { processed: 1, paused: 0 });
            }
            if !self.selects(&job.job_kind) {
                self.defer_dequeued(queue, &message, &job, UNSELECTED_JOB_DELAY_SECS).await?;
                emit_operation(
                    &log_sink,
                    Operation {
                        operation: "worker job deferred",
                        outcome: "deferred",
                        retry_after_secs: Some(u64::from(UNSELECTED_JOB_DELAY_SECS)),
                        ..Operation::default()
                    },
                    false,
                );
                return Ok(ProcessReport { processed: 1, paused: 0 });
            }
            if message.dequeue_count >= POISON_THRESHOLD {
                emit_operation(
                    &log_sink,
                    Operation {
                        operation: "worker job moved to poison",
                        outcome: "poisoned",
                        error_kind: Some("retry_exhausted"),
                        error: Some("queue dequeue threshold reached"),
                        ..Operation::default()
                    },
                    true,
                );
                self.store.move_to_poison(queue, &message).await?;
                return Ok(ProcessReport { processed: 1, paused: 0 });
            }
            let outcome = self.process_job(queue, &message, &job, now_secs).await?;
            Ok(ProcessReport {
                processed: 1,
                paused: usize::from(matches!(outcome, JobExecutionOutcome::Deferred(_))),
            })
        }
        .enrich(
            &log_sink,
            CorrelationContext {
                correlation_id: job.correlation_id.clone(),
            },
        )
        .enrich(&log_sink, job_context(queue, &message, &job))
        .await
    }

    fn selects(&self, kind: &str) -> bool {
        self.worker_kinds.is_empty()
            || self.worker_kinds.iter().any(|selected| match selected {
                WorkerKind::Code => kind == "code",
                WorkerKind::Docs => kind == "docs",
                WorkerKind::Git => kind == "git",
                WorkerKind::Hosting => kind == "hosting",
                WorkerKind::Coverage => kind == "coverage",
            })
    }

    async fn process_job(
        &self,
        queue: &str,
        message: &DequeuedMessage,
        job: &JobMessage,
        now_secs: i64,
    ) -> Result<JobExecutionOutcome, ohno::AppError> {
        let traffic_class = if queue == self.store.names().refresh_queue() {
            TrafficClass::Refresh
        } else {
            TrafficClass::OnDemand
        };
        let client = self.client.with_traffic_class(traffic_class);
        let stopwatch = tick::Clock::new_tokio().stopwatch();
        emit_operation(
            &sink(),
            Operation {
                operation: "worker job started",
                outcome: "started",
                ..Operation::default()
            },
            false,
        );
        let result = async {
            let execution = match job.job_kind.as_str() {
                "code" => self.collect_code(&client, job, now_secs).await?,
                "docs" => self.collect_docs(&client, job, now_secs).await?,
                "git" => self.collect_git(&client, job, now_secs).await?,
                "hosting" => self.collect_hosting(&client, job, now_secs).await?,
                "coverage" => self.collect_coverage(&client, job, now_secs).await?,
                kind => {
                    self.store.move_to_poison(queue, message).await?;
                    emit_operation(
                        &sink(),
                        Operation {
                            operation: "unknown worker job kind moved to poison",
                            outcome: "poisoned",
                            error_kind: Some("invalid_job"),
                            error: Some(kind),
                            ..Operation::default()
                        },
                        true,
                    );
                    JobExecutionOutcome::Completed
                }
            };
            match execution {
                JobExecutionOutcome::Completed | JobExecutionOutcome::Unavailable => {
                    self.store
                        .release_claim(
                            &job.job_kind,
                            &job.target_key,
                            &claim_token(queue == self.store.names().refresh_queue(), job),
                        )
                        .await?;
                    self.store.delete_job(queue, message).await?;
                }
                JobExecutionOutcome::Deferred(delay) => {
                    let delay_secs = delay.as_secs().clamp(1, u64::from(VISIBILITY_TIMEOUT_SECS));
                    let delay_secs = u32::try_from(delay_secs).expect("the clamped visibility delay fits in u32");
                    self.defer_dequeued(queue, message, job, delay_secs).await?;
                    emit_operation(
                        &sink(),
                        Operation {
                            operation: "worker job deferred by provider rate limit",
                            outcome: "deferred",
                            retry_after_secs: Some(u64::from(delay_secs)),
                            ..Operation::default()
                        },
                        false,
                    );
                }
            }
            Ok(execution)
        }
        .await;
        let outcome = match &result {
            Ok(JobExecutionOutcome::Completed) => "completed",
            Ok(JobExecutionOutcome::Unavailable) => "unavailable",
            Ok(JobExecutionOutcome::Deferred(_)) => "deferred",
            Err(_) => "failed",
        };
        let duration_ms = u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX);
        let failure = result.as_ref().err().map(ToString::to_string);
        emit_operation(
            &sink(),
            Operation {
                operation: "worker job completed",
                duration_ms: Some(duration_ms),
                outcome,
                error_kind: failure.as_ref().map(|_| "worker"),
                error: failure.as_deref(),
                ..Operation::default()
            },
            failure.is_some(),
        );
        result
    }

    async fn collect_code(&self, client: &ProviderClient, job: &JobMessage, now_secs: i64) -> Result<JobExecutionOutcome, ohno::AppError> {
        let (name, version) = crate_target(&job.target_key)?;
        let path = artifact_blob_path(ArtifactKind::Code, name, version, None).map_err(|error| app_err!("{error}"))?;
        self.collect_immutable(
            &path,
            job,
            now_secs,
            crate::workers::providers::code::collect_controlled(client, &self.providers, &job.target_key),
        )
        .await
    }

    async fn collect_docs(&self, client: &ProviderClient, job: &JobMessage, now_secs: i64) -> Result<JobExecutionOutcome, ohno::AppError> {
        let (name, version) = crate_target(&job.target_key)?;
        let path = artifact_blob_path(ArtifactKind::Docs, name, version, None).map_err(|error| app_err!("{error}"))?;
        self.collect_immutable(
            &path,
            job,
            now_secs,
            crate::workers::providers::docs::collect_controlled(client, &self.providers, &job.target_key),
        )
        .await
    }

    async fn collect_git(&self, client: &ProviderClient, job: &JobMessage, now_secs: i64) -> Result<JobExecutionOutcome, ohno::AppError> {
        self.collect_repo(
            ArtifactKind::Git,
            job,
            now_secs,
            crate::workers::providers::git::collect_controlled(client, &self.providers, &job.target_key, now_secs),
        )
        .await
    }

    async fn collect_hosting(
        &self,
        client: &ProviderClient,
        job: &JobMessage,
        now_secs: i64,
    ) -> Result<JobExecutionOutcome, ohno::AppError> {
        let repo = RepoSpec::parse(&Url::parse(&job.target_key).map_err(|cause| app_err!("invalid repository target: {cause}"))?)
            .map_err(|cause| app_err!("invalid repository target: {cause}"))?;
        let path = artifact_blob_path(ArtifactKind::Hosting, "", "", Some(&repo)).map_err(|error| app_err!("{error}"))?;
        let existing = self.store.read_artifact_with_etag::<HostingPayload>(&path).await?;
        if existing
            .as_ref()
            .is_some_and(|(artifact, _)| is_ready(artifact) && collected_at(artifact) >= now_secs)
        {
            return Ok(JobExecutionOutcome::Completed);
        }
        match crate::workers::providers::hosting::collect(client, &self.providers, Some(&self.store), &job.target_key, now_secs).await {
            Ok(crate::workers::providers::hosting::HostingOutcome::Ready(data)) => {
                self.write_conditional(
                    &path,
                    &ArtifactEnvelope::ready(now_secs, data),
                    existing.as_ref().map(|(_, etag)| etag.as_str()),
                )
                .await?;
                self.store
                    .advance_target_refresh(&job.job_kind, &job.target_key, now_secs.saturating_add(REFRESH_INTERVAL_SECS))
                    .await?;
                Ok(JobExecutionOutcome::Completed)
            }
            Ok(crate::workers::providers::hosting::HostingOutcome::RateLimited(delay)) => Ok(JobExecutionOutcome::Deferred(delay)),
            Err(error) => {
                let message = error.to_string();
                emit_operation(
                    &sink(),
                    Operation {
                        operation: "focused worker collection failed",
                        outcome: "failed",
                        error_kind: Some("provider"),
                        error: Some(&message),
                        upstream_service: Some(hosting_service(&job.target_key)),
                        ..Operation::default()
                    },
                    true,
                );
                if !existing.as_ref().is_some_and(|(artifact, _)| is_ready(artifact)) {
                    self.write_conditional(
                        &path,
                        &ArtifactEnvelope::<HostingPayload>::unavailable(now_secs, now_secs.saturating_add(UNAVAILABLE_TTL_SECS)),
                        existing.as_ref().map(|(_, etag)| etag.as_str()),
                    )
                    .await?;
                    return Ok(JobExecutionOutcome::Unavailable);
                }
                Ok(JobExecutionOutcome::Completed)
            }
        }
    }

    async fn collect_coverage(
        &self,
        client: &ProviderClient,
        job: &JobMessage,
        now_secs: i64,
    ) -> Result<JobExecutionOutcome, ohno::AppError> {
        self.collect_repo(
            ArtifactKind::Coverage,
            job,
            now_secs,
            crate::workers::providers::coverage::collect_controlled(client, &self.providers, &job.target_key),
        )
        .await
    }

    async fn collect_repo<T>(
        &self,
        kind: ArtifactKind,
        job: &JobMessage,
        now_secs: i64,
        collection: impl Future<Output = Result<UpstreamOutcome<T>, ohno::AppError>>,
    ) -> Result<JobExecutionOutcome, ohno::AppError>
    where
        T: DeserializeOwned + Serialize + Sync,
    {
        let repo = RepoSpec::parse(&Url::parse(&job.target_key).map_err(|cause| app_err!("invalid repository target: {cause}"))?)
            .map_err(|cause| app_err!("invalid repository target: {cause}"))?;
        let path = artifact_blob_path(kind, "", "", Some(&repo)).map_err(|error| app_err!("{error}"))?;
        let existing = self.store.read_artifact_with_etag::<T>(&path).await?;
        if existing
            .as_ref()
            .is_some_and(|(artifact, _)| is_ready(artifact) && collected_at(artifact) >= now_secs)
        {
            return Ok(JobExecutionOutcome::Completed);
        }
        let collection = collection.await;
        match collection {
            Ok(UpstreamOutcome::Ready(data)) => {
                self.write_conditional(
                    &path,
                    &ArtifactEnvelope::ready(now_secs, data),
                    existing.as_ref().map(|(_, etag)| etag.as_str()),
                )
                .await?;
                self.store
                    .advance_target_refresh(&job.job_kind, &job.target_key, now_secs.saturating_add(REFRESH_INTERVAL_SECS))
                    .await?;
                Ok(JobExecutionOutcome::Completed)
            }
            Ok(UpstreamOutcome::Deferred(delay)) => Ok(JobExecutionOutcome::Deferred(delay)),
            Err(error) => {
                let message = error.to_string();
                emit_operation(
                    &sink(),
                    Operation {
                        operation: "focused worker collection failed",
                        outcome: "failed",
                        error_kind: Some("provider"),
                        error: Some(&message),
                        upstream_service: Some(job_service(&job.job_kind, &job.target_key)),
                        ..Operation::default()
                    },
                    true,
                );
                if !existing.as_ref().is_some_and(|(artifact, _)| is_ready(artifact)) {
                    self.write_conditional(
                        &path,
                        &ArtifactEnvelope::<T>::unavailable(now_secs, now_secs.saturating_add(UNAVAILABLE_TTL_SECS)),
                        existing.as_ref().map(|(_, etag)| etag.as_str()),
                    )
                    .await?;
                    return Ok(JobExecutionOutcome::Unavailable);
                }
                Ok(JobExecutionOutcome::Completed)
            }
        }
    }

    async fn collect_immutable<T>(
        &self,
        path: &str,
        job: &JobMessage,
        now_secs: i64,
        collection: impl Future<Output = Result<UpstreamOutcome<T>, ohno::AppError>>,
    ) -> Result<JobExecutionOutcome, ohno::AppError>
    where
        T: DeserializeOwned + Serialize + Sync,
    {
        let existing = self.store.read_artifact_with_etag::<T>(path).await?;
        if let Some((artifact, _)) = &existing {
            match artifact {
                ArtifactEnvelope::Ready { .. } => return Ok(JobExecutionOutcome::Completed),
                ArtifactEnvelope::Unavailable { expires_at, .. } if *expires_at > now_secs => {
                    return Ok(JobExecutionOutcome::Completed);
                }
                ArtifactEnvelope::Unavailable { .. } => {}
            }
        }
        let (envelope, outcome) = match collection.await {
            Ok(UpstreamOutcome::Ready(data)) => (ArtifactEnvelope::ready(now_secs, data), JobExecutionOutcome::Completed),
            Ok(UpstreamOutcome::Deferred(delay)) => return Ok(JobExecutionOutcome::Deferred(delay)),
            Err(error) => {
                let message = error.to_string();
                emit_operation(
                    &sink(),
                    Operation {
                        operation: "focused worker collection failed",
                        outcome: "failed",
                        error_kind: Some("provider"),
                        error: Some(&message),
                        upstream_service: Some(job_service(&job.job_kind, &job.target_key)),
                        ..Operation::default()
                    },
                    true,
                );
                (
                    ArtifactEnvelope::unavailable(now_secs, now_secs.saturating_add(UNAVAILABLE_TTL_SECS)),
                    JobExecutionOutcome::Unavailable,
                )
            }
        };
        self.write_conditional(path, &envelope, existing.as_ref().map(|(_, etag)| etag.as_str()))
            .await?;
        Ok(outcome)
    }

    async fn write_conditional<T>(
        &self,
        path: &str,
        envelope: &ArtifactEnvelope<T>,
        expected_etag: Option<&str>,
    ) -> Result<(), ohno::AppError>
    where
        T: DeserializeOwned + Serialize + Sync,
    {
        let written = match expected_etag {
            Some(etag) => self.store.write_artifact_if_match(path, etag, envelope).await?,
            None => self.store.write_artifact_if_absent(path, envelope).await?,
        };
        if written {
            return Ok(());
        }
        if self
            .store
            .read_artifact_with_etag::<T>(path)
            .await?
            .is_some_and(|(artifact, _)| is_ready(&artifact))
        {
            return Ok(());
        }
        Err(app_err!("worker artifact changed during conditional write"))
    }
}

/// Counts completed and quota-paused messages from one bounded queue pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessReport {
    /// Messages durably completed or moved to poison.
    pub processed: usize,
    /// Messages deferred for a later run by an upstream rate limit.
    pub paused: usize,
}

/// Describes whether a dequeued job completed or must return to Queue visibility.
enum JobExecutionOutcome {
    /// The provider result is durable and the job claim can be released.
    Completed,
    /// The provider failed, but an unavailable result was durably written.
    Unavailable,
    /// The provider requested a retry after this delay.
    Deferred(Duration),
}

fn crate_target(target_key: &str) -> Result<(&str, &str), ohno::AppError> {
    target_key
        .rsplit_once('@')
        .filter(|(name, version)| !name.is_empty() && !version.is_empty())
        .ok_or_else(|| app_err!("crate worker target must be '<crate>@<version>'"))
}

fn is_ready<T>(artifact: &ArtifactEnvelope<T>) -> bool {
    matches!(artifact, ArtifactEnvelope::Ready { .. })
}

fn collected_at<T>(artifact: &ArtifactEnvelope<T>) -> i64 {
    match artifact {
        ArtifactEnvelope::Ready { collected_at, .. } | ArtifactEnvelope::Unavailable { collected_at, .. } => *collected_at,
    }
}

fn claim_token(refresh: bool, job: &JobMessage) -> String {
    let input = if refresh {
        format!("refresh:{}:{}:{}", job.job_kind, job.target_key, job.enqueued_at)
    } else {
        format!("{}:{}:{}", job.job_kind, job.target_key, job.enqueued_at)
    };
    blake3::hash(input.as_bytes()).to_hex().to_string()
}

fn validate_job(job: &JobMessage) -> Result<(), ohno::AppError> {
    match job.job_kind.as_str() {
        "code" | "docs" => _ = crate_target(&job.target_key)?,
        "git" | "hosting" | "coverage" => {
            let url = Url::parse(&job.target_key).map_err(|cause| app_err!("invalid repository target: {cause}"))?;
            RepoSpec::parse(&url).map_err(|cause| app_err!("invalid repository target: {cause}"))?;
        }
        kind => return Err(app_err!("unknown worker job kind {kind}")),
    }
    Ok(())
}

fn job_context(queue: &str, message: &DequeuedMessage, job: &JobMessage) -> JobContext {
    let (package_name, package_version) = match job.job_kind.as_str() {
        "code" | "docs" => {
            let (name, version) = job.target_key.rsplit_once('@').unwrap_or(("", ""));
            (Some(name.to_owned()), Some(version.to_owned()))
        }
        _ => (None, None),
    };
    let repo_spec = matches!(job.job_kind.as_str(), "git" | "hosting" | "coverage").then(|| job.target_key.clone());
    JobContext {
        queue: queue.to_owned(),
        queue_message_id: message.message_id.clone(),
        attempt: u64::from(message.dequeue_count),
        job_kind: job.job_kind.clone(),
        target_key: job.target_key.clone(),
        package_name,
        package_version,
        repo_spec,
    }
}

fn job_service(job_kind: &str, target_key: &str) -> &'static str {
    match job_kind {
        "code" => "crates_io",
        "docs" => "docs_rs",
        "git" => "git",
        "hosting" => hosting_service(target_key),
        "coverage" => "codecov",
        _ => "unknown",
    }
}

fn hosting_service(target_key: &str) -> &'static str {
    if target_key.starts_with("https://github.com/") {
        "github"
    } else if target_key.starts_with("https://codeberg.org/") {
        "codeberg"
    } else {
        "unknown"
    }
}

struct Timestamp;

impl Timestamp {
    fn now_secs() -> i64 {
        jiff::Timestamp::now().as_second()
    }
}

async fn shutdown_signal() -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            result = terminate.recv() => result.map_or_else(
                || Err(std::io::Error::other("SIGTERM stream closed")),
                |_| Ok(()),
            ),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
