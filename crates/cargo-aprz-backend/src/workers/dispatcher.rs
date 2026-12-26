// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZeroUsize;
use core::time::Duration;

use cargo_aprz_protocol::{ArtifactEnvelope, ArtifactKind, HostingPayload, RepoSpec, artifact_blob_path};
use futures_util::{StreamExt as _, stream};
use ohno::app_err;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::config::{WorkerKind, WorkerOptions};
use crate::storage::{DequeuedMessage, FactStore, JobMessage, fact_store_from_options};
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
    tracing::info!(
        concurrency = dispatcher.concurrency,
        ondemand_reserve = dispatcher.ondemand_reserve,
        worker_kinds = ?dispatcher.worker_kinds,
        "run-worker started"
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
    github_quota_reserve: i64,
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
        github_quota_reserve: i64,
    ) -> Self {
        let concurrency = concurrency.get();
        Self {
            store,
            providers,
            client: ProviderClient::default(),
            worker_kinds,
            concurrency,
            ondemand_reserve: ondemand_reserve.min(concurrency),
            github_quota_reserve,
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

    async fn quota_deferral_delay(&self, queue: &str, job: &JobMessage, now_secs: i64) -> Result<Option<u32>, ohno::AppError> {
        if queue != self.store.names().refresh_queue() || job.job_kind != "hosting" {
            return Ok(None);
        }
        let repo = RepoSpec::parse(&Url::parse(&job.target_key).map_err(|cause| app_err!("invalid repository target: {cause}"))?)
            .map_err(|cause| app_err!("invalid repository target: {cause}"))?;
        if repo.host() != "github.com" {
            return Ok(None);
        }
        let Some((remaining, reset_at)) = self.store.read_github_quota().await? else {
            return Ok(None);
        };
        if remaining >= self.github_quota_reserve || reset_at <= now_secs {
            return Ok(None);
        }
        let delay = reset_at.saturating_sub(now_secs).clamp(1, i64::from(VISIBILITY_TIMEOUT_SECS));
        let delay = u32::try_from(delay).expect("the positive clamped visibility delay fits in u32");
        Ok(Some(delay))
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
        let Ok(job) = job else {
            tracing::warn!(queue, "invalid worker job moved to poison");
            self.store.move_to_poison(queue, &message).await?;
            return Ok(ProcessReport { processed: 1, paused: 0 });
        };
        if validate_job(&job).is_err() {
            tracing::warn!(queue, job_kind = %job.job_kind, target_key = %job.target_key, "invalid worker job moved to poison");
            self.store.move_to_poison(queue, &message).await?;
            return Ok(ProcessReport { processed: 1, paused: 0 });
        }
        if !self.selects(&job.job_kind) {
            self.defer_dequeued(queue, &message, &job, UNSELECTED_JOB_DELAY_SECS).await?;
            tracing::info!(
                queue,
                job_kind = %job.job_kind,
                target_key = %job.target_key,
                delay_secs = UNSELECTED_JOB_DELAY_SECS,
                "worker job deferred"
            );
            return Ok(ProcessReport { processed: 1, paused: 0 });
        }
        if let Some(delay) = self.quota_deferral_delay(queue, &job, now_secs).await? {
            self.defer_dequeued(queue, &message, &job, delay).await?;
            tracing::info!(
                queue,
                job_kind = %job.job_kind,
                target_key = %job.target_key,
                delay_secs = delay,
                "worker job deferred"
            );
            return Ok(ProcessReport { processed: 1, paused: 1 });
        }
        if message.dequeue_count >= POISON_THRESHOLD {
            tracing::warn!(
                queue,
                job_kind = %job.job_kind,
                target_key = %job.target_key,
                dequeue_count = message.dequeue_count,
                "worker job moved to poison"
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
        let stopwatch = tick::Clock::new_tokio().stopwatch();
        tracing::info!(
            queue,
            job_kind = %job.job_kind,
            target_key = %job.target_key,
            "worker job started"
        );
        let result = async {
            let execution = match job.job_kind.as_str() {
                "code" => {
                    self.collect_code(job, now_secs).await?;
                    JobExecutionOutcome::Completed
                }
                "docs" => {
                    self.collect_docs(job, now_secs).await?;
                    JobExecutionOutcome::Completed
                }
                "git" => {
                    self.collect_git(job, now_secs).await?;
                    JobExecutionOutcome::Completed
                }
                "hosting" => self.collect_hosting(job, now_secs).await?,
                "coverage" => {
                    self.collect_coverage(job, now_secs).await?;
                    JobExecutionOutcome::Completed
                }
                kind => {
                    self.store.move_to_poison(queue, message).await?;
                    tracing::warn!(job_kind = kind, "unknown worker job kind moved to poison");
                    JobExecutionOutcome::Completed
                }
            };
            match execution {
                JobExecutionOutcome::Completed => {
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
                    tracing::info!(
                        queue,
                        job_kind = %job.job_kind,
                        target_key = %job.target_key,
                        delay_secs,
                        "worker job deferred by provider rate limit"
                    );
                }
            }
            Ok(execution)
        }
        .await;
        let outcome = match &result {
            Ok(JobExecutionOutcome::Completed) => "completed",
            Ok(JobExecutionOutcome::Deferred(_)) => "deferred",
            Err(_) => "failed",
        };
        tracing::info!(
            queue,
            job_kind = %job.job_kind,
            target_key = %job.target_key,
            outcome,
            duration_ms = stopwatch.elapsed().as_millis(),
            "worker job completed"
        );
        result
    }

    async fn collect_code(&self, job: &JobMessage, now_secs: i64) -> Result<(), ohno::AppError> {
        let (name, version) = crate_target(&job.target_key)?;
        let path = artifact_blob_path(ArtifactKind::Code, name, version, None).map_err(|error| app_err!("{error}"))?;
        self.collect_immutable(
            &path,
            job,
            now_secs,
            crate::workers::providers::code::collect(&self.client, &self.providers, &job.target_key),
        )
        .await
    }

    async fn collect_docs(&self, job: &JobMessage, now_secs: i64) -> Result<(), ohno::AppError> {
        let (name, version) = crate_target(&job.target_key)?;
        let path = artifact_blob_path(ArtifactKind::Docs, name, version, None).map_err(|error| app_err!("{error}"))?;
        self.collect_immutable(
            &path,
            job,
            now_secs,
            crate::workers::providers::docs::collect(&self.client, &self.providers, &job.target_key),
        )
        .await
    }

    async fn collect_git(&self, job: &JobMessage, now_secs: i64) -> Result<(), ohno::AppError> {
        self.collect_repo(
            ArtifactKind::Git,
            job,
            now_secs,
            crate::workers::providers::git::collect(&self.providers, &job.target_key, now_secs),
        )
        .await
    }

    async fn collect_hosting(&self, job: &JobMessage, now_secs: i64) -> Result<JobExecutionOutcome, ohno::AppError> {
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
        match crate::workers::providers::hosting::collect(&self.client, &self.providers, Some(&self.store), &job.target_key, now_secs).await
        {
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
                tracing::warn!(error = %error, job_kind = %job.job_kind, "focused worker collection failed");
                if !existing.as_ref().is_some_and(|(artifact, _)| is_ready(artifact)) {
                    self.write_conditional(
                        &path,
                        &ArtifactEnvelope::<HostingPayload>::unavailable(now_secs, now_secs.saturating_add(UNAVAILABLE_TTL_SECS)),
                        existing.as_ref().map(|(_, etag)| etag.as_str()),
                    )
                    .await?;
                }
                Ok(JobExecutionOutcome::Completed)
            }
        }
    }

    async fn collect_coverage(&self, job: &JobMessage, now_secs: i64) -> Result<(), ohno::AppError> {
        self.collect_repo(
            ArtifactKind::Coverage,
            job,
            now_secs,
            crate::workers::providers::coverage::collect(&self.client, &self.providers, &job.target_key),
        )
        .await
    }

    async fn collect_repo<T>(
        &self,
        kind: ArtifactKind,
        job: &JobMessage,
        now_secs: i64,
        collection: impl Future<Output = Result<T, ohno::AppError>>,
    ) -> Result<(), ohno::AppError>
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
            return Ok(());
        }
        let collection = collection.await;
        match collection {
            Ok(data) => {
                self.write_conditional(
                    &path,
                    &ArtifactEnvelope::ready(now_secs, data),
                    existing.as_ref().map(|(_, etag)| etag.as_str()),
                )
                .await?;
                self.store
                    .advance_target_refresh(&job.job_kind, &job.target_key, now_secs.saturating_add(REFRESH_INTERVAL_SECS))
                    .await
            }
            Err(error) => {
                tracing::warn!(error = %error, job_kind = %job.job_kind, "focused worker collection failed");
                if existing.as_ref().is_some_and(|(artifact, _)| is_ready(artifact)) {
                    Ok(())
                } else {
                    self.write_conditional(
                        &path,
                        &ArtifactEnvelope::<T>::unavailable(now_secs, now_secs.saturating_add(UNAVAILABLE_TTL_SECS)),
                        existing.as_ref().map(|(_, etag)| etag.as_str()),
                    )
                    .await
                }
            }
        }
    }

    async fn collect_immutable<T>(
        &self,
        path: &str,
        job: &JobMessage,
        now_secs: i64,
        collection: impl Future<Output = Result<T, ohno::AppError>>,
    ) -> Result<(), ohno::AppError>
    where
        T: DeserializeOwned + Serialize + Sync,
    {
        let existing = self.store.read_artifact_with_etag::<T>(path).await?;
        if let Some((artifact, _)) = &existing {
            match artifact {
                ArtifactEnvelope::Ready { .. } => return Ok(()),
                ArtifactEnvelope::Unavailable { expires_at, .. } if *expires_at > now_secs => return Ok(()),
                ArtifactEnvelope::Unavailable { .. } => {}
            }
        }
        let envelope = match collection.await {
            Ok(data) => ArtifactEnvelope::ready(now_secs, data),
            Err(error) => {
                tracing::warn!(error = %error, job_kind = %job.job_kind, "focused worker collection failed");
                ArtifactEnvelope::unavailable(now_secs, now_secs.saturating_add(UNAVAILABLE_TTL_SECS))
            }
        };
        self.write_conditional(path, &envelope, existing.as_ref().map(|(_, etag)| etag.as_str()))
            .await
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
    /// Refresh hosting messages left for a later run because quota is reserved.
    pub paused: usize,
}

/// Describes whether a dequeued job completed or must return to Queue visibility.
enum JobExecutionOutcome {
    /// The provider result is durable and the job claim can be released.
    Completed,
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
