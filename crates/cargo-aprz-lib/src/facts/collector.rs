// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Two-wave HTTP client for the public cargo-aprz Fact Service.

use core::time::Duration;
use std::collections::VecDeque;
use std::fmt::{Display, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cargo_aprz_protocol::{
    CodePayload, CoveragePayload, CrateCatalogPayload, DocsPayload, GitPayload, HostingPayload, OwnerPayloadKind, RepoSpec, StatusEnvelope,
    VersionCatalogPayload, code_url_path, coverage_url_path, crate_url_path, docs_url_path, git_url_path, hosting_url_path,
    version_url_path,
};
use compact_str::CompactString;
use fetch::http::header::{ACCEPT, RETRY_AFTER};
use fetch::tokio::TokioDeps;
use fetch::{HeaderMap, HttpClient, HttpError, Recovery, StatusCode};
use futures_util::stream::{FuturesUnordered, TryStreamExt};
use jiff::Timestamp;
use jiff::civil::Date;
use ohno::{IntoAppError, app_err};
use semver::Version;
use tick::{Clock, FutureExt, Stopwatch};
use tokio::sync::{Notify, OnceCell};
use url::Url;

use super::advisories::{AdvisoryCounts, AdvisoryData};
use super::codebase::{CodeData, GitData};
use super::coverage::CoverageData;
use super::crates::{CrateOverallData, CrateVersionData, CratesData, Owner, OwnerKind, RustEdition};
use super::docs::{DocsData, DocsMetrics};
use super::hosting::{HostingData, hosting_data_from_payload_at};
use super::progress::Progress;
use super::{BugLabelMatcher, CrateFacts, CrateRef, CrateSpec, ProviderResult};
use crate::{HashMap, HashSet, Result};

const POLL_INTERVAL_MIN: Duration = Duration::from_secs(1);
/// Bounds request initiation while allowing short bursts to use the available capacity.
const MAX_REQUESTS_PER_SECOND: u64 = 100;
/// Refills the request bucket at a cadence aligned with the initiation rate.
const TOKEN_REFILL_INTERVAL: Duration = Duration::from_millis(10);
/// Bounds in-flight streams well below HTTP/2 `SETTINGS_MAX_CONCURRENT_STREAMS`, smoothing CDN/origin burst pressure.
const MAX_OUTSTANDING_REQUESTS: usize = 10;
/// Bounds one transport attempt while the CLI remains responsible for overall retry timing.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);
/// Backs off long enough for short service disruptions without exceeding a practical CLI recovery window.
const TRANSIENT_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];
/// Keeps a server-supplied retry delay from extending the bounded CLI recovery schedule indefinitely.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
// A short list preserves useful context without letting long-lived pending work dominate the progress display.
const MAX_DISPLAYED_PENDING: usize = 3;

type CatalogMemo = Arc<Mutex<HashMap<Arc<str>, Arc<OnceCell<Result<Arc<StatusEnvelope<CrateCatalogPayload>>>>>>>>;
type RepoMemo = Arc<Mutex<HashMap<RepoSpec, Arc<OnceCell<Result<Arc<RepositoryFacts>>>>>>>;

/// Classifies one Fact Service request attempt for the unified retry loop.
enum RequestAttemptError {
    /// A later attempt can recover from the error after the selected delay.
    Transient {
        /// Original request or response failure shown when retries are exhausted.
        error: ohno::AppError,
        /// Server-provided delay to clamp against the CLI retry schedule.
        retry_after: Option<Duration>,
    },
    /// No retry can change the request or response outcome.
    Permanent(ohno::AppError),
}

impl RequestAttemptError {
    /// Classifies an HTTP transport error using its recovery contract.
    fn transport(url: &Url, operation: &str, error: &HttpError) -> Self {
        // A non-exhaustive recovery classification only forbids retry when it explicitly says never.
        let is_transient = error.recovery().kind().as_str() != "never" || is_retryable_http2_error(error);
        let error = app_err!("Fact Service {operation} for '{url}': {}", format_transport_error(error));
        if is_transient {
            Self::Transient { error, retry_after: None }
        } else {
            Self::Permanent(error)
        }
    }

    /// Classifies a non-success HTTP response without hiding its status.
    fn response(url: &Url, status: StatusCode, headers: &HeaderMap) -> Self {
        let error = app_err!("Fact Service URL '{url}' returned HTTP {}", status.as_u16());
        if status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            Self::Transient {
                error,
                retry_after: retry_after_delay(status, headers),
            }
        } else {
            Self::Permanent(error)
        }
    }
}

/// Maintains the collection progress pair behind one lock.
///
/// The pair always advances through this type, and snapshots observe `total` and
/// `completed` from the same transition point, so `completed <= total` holds for
/// every rendered sample.
struct ProgressCounters {
    values: Mutex<(u64, u64)>,
}

impl ProgressCounters {
    /// Creates progress counters with the initial request total.
    fn new(total: u64) -> Self {
        Self {
            values: Mutex::new((total, 0)),
        }
    }

    /// Adds newly discovered resources to the total.
    fn add_total(&self, amount: u64) {
        let mut values = self.values.lock().expect("progress counter lock is not poisoned");
        values.0 = values
            .0
            .checked_add(amount)
            .expect("the number of collection resources fits in u64");
    }

    /// Removes a planned resource that cannot be requested.
    fn sub_total(&self, amount: u64) {
        let mut values = self.values.lock().expect("progress counter lock is not poisoned");
        values.0 = values
            .0
            .checked_sub(amount)
            .expect("collection cannot remove more resources than its current total");
        assert!(
            values.1 <= values.0,
            "removing planned resources cannot make completed progress exceed the total"
        );
    }

    /// Records one completed resource.
    fn inc_completed(&self) {
        let mut values = self.values.lock().expect("progress counter lock is not poisoned");
        values.1 = values
            .1
            .checked_add(1)
            .expect("the number of completed collection resources fits in u64");
        assert!(
            values.1 <= values.0,
            "a resource is added to the total before its completion can advance progress"
        );
    }

    /// Returns an atomic snapshot of total and completed resources.
    fn snapshot(&self) -> (u64, u64) {
        *self.values.lock().expect("progress counter lock is not poisoned")
    }
}

/// Coordinates request initiation and active response handling across collector tasks.
struct RequestLimiter {
    /// Runs refill and permit waits against the same deterministic time source as collection.
    clock: Clock,
    /// Measures elapsed time for token refills without advancing the collector clock.
    stopwatch: Stopwatch,
    /// Number of tokens retained for short request bursts and restored during steady refill.
    rate_capacity: u64,
    /// Elapsed time required to restore one request token.
    refill_interval: Duration,
    /// Maximum number of requests that may hold response-processing capacity.
    max_outstanding: usize,
    /// Progress-only mirror of the waiter queues, updated while `state` is locked.
    queued: AtomicU64,
    /// Protects token, capacity, and queue transitions so admission, cancellation, and wakeup cannot interleave.
    ///
    /// The two waiter queues together always contain one entry for every queued request, and `queued`
    /// reflects their combined length after each transition. Initial probes are considered before
    /// retry probes, and only the current head may enter the request lifecycle.
    state: Mutex<LimiterState>,
}

/// Stores the mutable admission state protected by [`RequestLimiter::state`].
struct LimiterState {
    /// Tokens available for immediate request initiation.
    tokens: u64,
    /// Stopwatch instant represented by the most recent refill boundary.
    last_refill: Duration,
    /// Requests that currently hold a [`RequestPermit`].
    outstanding: usize,
    /// Monotonic identity assigned to the next waiter, preventing stale cancellation.
    next_waiter_id: u64,
    /// Requests making their initial probe, ordered by arrival.
    initial_queue: VecDeque<Waiter>,
    /// Requests retrying pending resources, ordered by arrival.
    retry_queue: VecDeque<Waiter>,
}

/// Identifies one queued request and the notification primitive that resumes it.
struct Waiter {
    /// Stable identity shared with the request's cancellation guard.
    id: u64,
    /// Wakes this request when it becomes the eligible queue head.
    notify: Arc<Notify>,
}

/// Reserves one outstanding request slot until the network response is consumed.
struct RequestPermit {
    /// Shared limiter that receives the outstanding slot when this permit drops.
    limiter: Arc<RequestLimiter>,
}

/// Removes a queued request if its acquisition future is cancelled.
struct WaitGuard<'a> {
    /// Shared limiter whose queue owns this guard's waiter.
    limiter: &'a RequestLimiter,
    /// Waiter identity used to locate the cancellation entry.
    id: u64,
    /// Selects the FIFO lane that owns this waiter.
    is_retry: bool,
    /// Prevents queue cleanup after this guard's request receives a permit.
    active: bool,
}

impl RequestLimiter {
    /// Builds a limiter with the collector's production request bounds.
    fn new(clock: &Clock) -> Arc<Self> {
        Self::with_limits(clock, MAX_REQUESTS_PER_SECOND, TOKEN_REFILL_INTERVAL, MAX_OUTSTANDING_REQUESTS)
    }

    /// Builds a limiter with explicit bounds for focused deterministic tests.
    fn with_limits(clock: &Clock, rate_capacity: u64, refill_interval: Duration, max_outstanding: usize) -> Arc<Self> {
        assert!(
            !refill_interval.is_zero(),
            "a request token refill interval must advance deterministic time"
        );
        Arc::new(Self {
            clock: clock.clone(),
            stopwatch: clock.stopwatch(),
            rate_capacity,
            refill_interval,
            max_outstanding,
            queued: AtomicU64::new(0),
            state: Mutex::new(LimiterState {
                tokens: rate_capacity,
                last_refill: Duration::ZERO,
                outstanding: 0,
                next_waiter_id: 0,
                initial_queue: VecDeque::new(),
                retry_queue: VecDeque::new(),
            }),
        })
    }

    /// Returns the number of requests currently waiting for admission.
    fn queued_count(&self) -> u64 {
        // Progress sampling does not read or synchronize limiter state.
        self.queued.load(Ordering::Relaxed)
    }

    /// Waits until request initiation has both rate and outstanding capacity.
    async fn acquire(self: &Arc<Self>, is_retry: bool) -> RequestPermit {
        let (id, notify) = {
            let mut state = self.state.lock().expect("request limiter state remains valid across lock scopes");
            let now = self.stopwatch.elapsed();
            state.refill(now, self.rate_capacity, self.refill_interval);
            if state.initial_queue.is_empty()
                && (!is_retry || state.retry_queue.is_empty())
                && state.outstanding < self.max_outstanding
                && state.tokens > 0
            {
                state.tokens -= 1;
                state.outstanding += 1;
                return RequestPermit { limiter: Arc::clone(self) };
            }

            let id = state.next_waiter_id;
            state.next_waiter_id = state
                .next_waiter_id
                .checked_add(1)
                .expect("a process cannot allocate every possible waiter identity");
            let notify = Arc::new(Notify::new());
            let waiter = Waiter {
                id,
                notify: Arc::clone(&notify),
            };
            if is_retry {
                state.retry_queue.push_back(waiter);
            } else {
                state.initial_queue.push_back(waiter);
            }
            // The counter is only a progress sample; the state lock orders queue transitions.
            self.queued.fetch_add(1, Ordering::Relaxed);
            (id, notify)
        };
        let mut guard = WaitGuard {
            limiter: self,
            id,
            is_retry,
            active: true,
        };

        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let sleep_for = {
                let mut state = self.state.lock().expect("request limiter state remains valid across lock scopes");
                let now = self.stopwatch.elapsed();
                state.refill(now, self.rate_capacity, self.refill_interval);
                if state.head_waiter_id() == Some(id) && state.outstanding < self.max_outstanding {
                    if state.tokens > 0 {
                        let waiter = state
                            .pop_head()
                            .expect("the selected queue head remains present while its waiter is active");
                        assert_eq!(waiter.id, id, "the selected queue head must match the waiter that observes it");
                        state.tokens -= 1;
                        state.outstanding += 1;
                        // The counter is only a progress sample; the state lock orders queue transitions.
                        self.queued.fetch_sub(1, Ordering::Relaxed);
                        guard.active = false;
                        state.wake_head();
                        return RequestPermit { limiter: Arc::clone(self) };
                    }
                    Some(state.time_until_next_token(now, self.refill_interval))
                } else {
                    None
                }
            };

            if let Some(delay) = sleep_for {
                tokio::select! {
                    () = self.clock.delay(delay) => {}
                    () = &mut notified => {}
                }
            } else {
                notified.await;
            }
        }
    }
}

impl Drop for RequestPermit {
    fn drop(&mut self) {
        let mut state = self
            .limiter
            .state
            .lock()
            .expect("request limiter state remains valid across lock scopes");
        state.outstanding = state
            .outstanding
            .checked_sub(1)
            .expect("every request permit represents one outstanding request");
        state.wake_head();
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }

        let mut state = self
            .limiter
            .state
            .lock()
            .expect("request limiter state remains valid across lock scopes");
        let was_head = state.head_waiter_id() == Some(self.id);
        assert!(
            state.remove_waiter(self.id, self.is_retry),
            "an active wait guard owns an entry in its selected queue"
        );
        // The counter is only a progress sample; the state lock orders queue transitions.
        self.limiter.queued.fetch_sub(1, Ordering::Relaxed);
        if was_head {
            state.wake_head();
        }
    }
}

impl LimiterState {
    /// Restores request tokens in whole refill intervals without banking a full bucket.
    fn refill(&mut self, now: Duration, rate_capacity: u64, refill_interval: Duration) {
        if self.tokens == rate_capacity {
            self.last_refill = now;
            return;
        }

        let gained = now.saturating_sub(self.last_refill).as_nanos() / refill_interval.as_nanos();
        if gained == 0 {
            return;
        }

        let available = u128::from(rate_capacity.saturating_sub(self.tokens));
        let applied = gained.min(available);
        self.tokens = self
            .tokens
            .saturating_add(u64::try_from(applied).expect("an applied refill never exceeds the request capacity"));
        if self.tokens == rate_capacity {
            self.last_refill = now;
            return;
        }

        let refill_nanos = applied.saturating_mul(refill_interval.as_nanos());
        let nanos_per_second = Duration::from_secs(1).as_nanos();
        let refill_duration = Duration::new(
            u64::try_from(refill_nanos / nanos_per_second).expect("elapsed refill intervals fit in Duration"),
            u32::try_from(refill_nanos % nanos_per_second).expect("subsecond refill nanoseconds fit in u32"),
        );
        self.last_refill = self.last_refill.saturating_add(refill_duration);
    }

    /// Returns how long the current head waits for its next token.
    fn time_until_next_token(&self, now: Duration, refill_interval: Duration) -> Duration {
        self.last_refill.saturating_add(refill_interval).saturating_sub(now)
    }

    /// Returns the globally eligible waiter, preferring initial probes to retries.
    fn head_waiter(&self) -> Option<&Waiter> {
        self.initial_queue.front().or_else(|| self.retry_queue.front())
    }

    /// Returns the identity of the globally eligible waiter.
    fn head_waiter_id(&self) -> Option<u64> {
        self.head_waiter().map(|waiter| waiter.id)
    }

    /// Wakes the globally eligible waiter after admission state changes.
    fn wake_head(&self) {
        if let Some(waiter) = self.head_waiter() {
            waiter.notify.notify_one();
        }
    }

    /// Removes the globally eligible waiter after it receives admission.
    fn pop_head(&mut self) -> Option<Waiter> {
        self.initial_queue.pop_front().or_else(|| self.retry_queue.pop_front())
    }

    /// Removes a cancelled waiter from its selected lane without changing the lane order.
    fn remove_waiter(&mut self, id: u64, is_retry: bool) -> bool {
        let queue = if is_retry { &mut self.retry_queue } else { &mut self.initial_queue };
        queue
            .iter()
            .position(|waiter| waiter.id == id)
            .and_then(|index| queue.remove(index))
            .is_some()
    }
}

/// Retrieves all shared facts through independent, multiplexed HTTP resources.
pub struct Collector {
    backend_url: Url,
    wait_timeout: Option<Duration>,
    http: HttpClient,
    clock: Clock,
    limiter: Arc<RequestLimiter>,
    bug_labels: Arc<BugLabelMatcher>,
    progress: Arc<dyn Progress>,
}

impl core::fmt::Debug for Collector {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Collector")
            .field("backend_url", &self.backend_url)
            .field("wait_timeout", &self.wait_timeout)
            .finish_non_exhaustive()
    }
}

impl Collector {
    /// Builds a direct Fact Service client.
    #[must_use]
    pub fn new(
        backend_url: Url,
        wait_timeout: Option<Duration>,
        bug_labels: Arc<BugLabelMatcher>,
        progress: impl Progress + 'static,
    ) -> Self {
        let clock = Clock::new_tokio();
        Self::new_with_clock(backend_url, wait_timeout, bug_labels, progress, &clock)
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "explicit builder closures document the disabled resilience layers in one pipeline"
    )]
    fn new_with_clock(
        backend_url: Url,
        wait_timeout: Option<Duration>,
        bug_labels: Arc<BugLabelMatcher>,
        progress: impl Progress + 'static,
        clock: &Clock,
    ) -> Self {
        let http = HttpClient::builder_tokio(TokioDeps {
            clock: clock.clone(),
            ..TokioDeps::default()
        })
        .tls_options(fetch::tls::TlsOptions::new_rustls())
        .insecure_allow_http()
        .standard_pipeline(|pipeline, _| {
            pipeline
                // RequestLimiter bounds concurrency; disabling the breaker prevents scale-out changes from hiding causes behind fast failures.
                .breaker(|breaker| breaker.disable())
                // The CLI owns one retry schedule across HTTP failures and response-body errors.
                .retry(|retry| retry.max_retry_attempts(0))
                .attempt_timeout(|timeout| timeout.timeout(ATTEMPT_TIMEOUT))
                .total_timeout(|timeout| timeout.disable())
        })
        .build();
        Self {
            backend_url,
            wait_timeout,
            http,
            clock: clock.clone(),
            limiter: RequestLimiter::new(clock),
            bug_labels,
            progress: Arc::new(progress),
        }
    }

    /// Collects each requested crate and streams dynamic facts as soon as catalog data is ready.
    ///
    /// # Errors
    ///
    /// Returns an error for transport, protocol, server, or overall wait-timeout failures.
    #[expect(
        clippy::too_many_lines,
        reason = "keeping the streaming futures and their shared state in one scope makes fail-fast cancellation of every sibling explicit"
    )]
    pub async fn collect(&self, crate_refs: &[CrateRef], _include_suggestions: bool) -> Result<impl Iterator<Item = CrateFacts>> {
        let _progress = ProgressCompletion::new(self.progress.as_ref());
        if crate_refs.is_empty() {
            return Ok(Vec::new().into_iter());
        }

        let stopwatch = self.clock.stopwatch();
        let references = deduplicate(crate_refs);
        let catalog_requests: CatalogMemo = Arc::new(Mutex::new(HashMap::default()));
        let repository_requests: RepoMemo = Arc::new(Mutex::new(HashMap::default()));
        let pending = Arc::new(PendingTracker::new(&self.clock));
        let package_count = references.len();
        let package_count_u64 = u64::try_from(package_count).expect("the number of packages fits in u64");
        let unique_crate_count = references.iter().map(CrateRef::name_arc).collect::<HashSet<_>>().len();
        let progress_counters = Arc::new(ProgressCounters::new(
            u64::try_from(unique_crate_count)
                .expect("the number of unique crates fits in u64")
                .checked_add(package_count_u64)
                .expect("the number of initial requests fits in u64"),
        ));

        self.set_collection_progress(
            package_count,
            package_count_u64,
            Arc::clone(&progress_counters),
            Arc::clone(&pending),
            Arc::clone(&self.limiter),
        );

        let mut in_flight = references
            .iter()
            .enumerate()
            .map(|(index, reference)| {
                let catalog_requests = Arc::clone(&catalog_requests);
                let repository_requests = Arc::clone(&repository_requests);
                let progress_counters = Arc::clone(&progress_counters);
                let pending = Arc::clone(&pending);
                let stopwatch = &stopwatch;
                async move {
                    let catalog = self
                        .crate_catalog(reference.name(), stopwatch, catalog_requests, &progress_counters)
                        .await?;
                    let Some(crate_data) = catalog.data().cloned() else {
                        // The initial total includes a version lookup for every package, but a missing crate has none.
                        progress_counters.sub_total(1);
                        return Ok((index, missing_crate(reference, ProviderResult::CrateNotFound)));
                    };
                    let version = match reference.version_arc() {
                        Some(version) => version,
                        None => Arc::new(
                            Version::parse(&crate_data.latest_version)
                                .into_app_err_with(|| format!("parsing latest version for crate '{}'", reference.name()))?,
                        ),
                    };
                    let spec = CrateSpec::from_arcs(reference.name_arc(), Arc::clone(&version));
                    let version_path = version_url_path(reference.name(), &version.to_string());
                    let version_envelope = self
                        .fetch_terminal::<VersionCatalogPayload>(&version_path, stopwatch, Some(&pending))
                        .await;
                    // Every terminal version catalog request completes exactly once, even when the request fails.
                    progress_counters.inc_completed();
                    let StatusEnvelope::Ready { data: version_data, .. } = version_envelope? else {
                        return Ok((index, missing_version(spec)));
                    };

                    // A found version always contributes code and docs; repository work is memoized separately.
                    progress_counters.add_total(2);
                    let repo = version_data.repo_spec.clone();
                    let code = async {
                        let path = code_url_path(reference.name(), &version.to_string());
                        self.fetch_dynamic::<CodePayload>(
                            &path,
                            &format!("{}/code", reference.name()),
                            stopwatch,
                            &progress_counters,
                            &pending,
                        )
                        .await
                    };
                    let docs = async {
                        let path = docs_url_path(reference.name(), &version.to_string());
                        self.fetch_dynamic::<DocsPayload>(
                            &path,
                            &format!("{}/docs", reference.name()),
                            stopwatch,
                            &progress_counters,
                            &pending,
                        )
                        .await
                    };
                    let repository = async {
                        match repo {
                            Some(repo) => self
                                .repository_facts_memo(repo, stopwatch, repository_requests, &progress_counters, &pending)
                                .await
                                .map(Some),
                            None => Ok(None),
                        }
                    };
                    let (code, docs, repository) = tokio::try_join!(code, docs, repository)?;
                    Self::assemble_facts(
                        FoundVersion {
                            reference: reference.clone(),
                            crate_data,
                            version_data,
                            version,
                            spec,
                        },
                        &code,
                        &docs,
                        repository.as_deref(),
                    )
                    .map(|fact| (index, fact))
                }
            })
            .collect::<FuturesUnordered<_>>();
        let mut facts = (0..package_count).map(|_| None).collect::<Vec<Option<CrateFacts>>>();
        while let Some((index, fact)) = in_flight.try_next().await? {
            facts[index] = Some(fact);
        }
        Ok(facts
            .into_iter()
            .map(|fact| fact.expect("every completed collection receives an ordered fact"))
            .collect::<Vec<_>>()
            .into_iter())
    }

    /// Registers the collection resource count and package count callback.
    fn set_collection_progress(
        &self,
        package_count: usize,
        package_count_u64: u64,
        counters: Arc<ProgressCounters>,
        pending: Arc<PendingTracker>,
        limiter: Arc<RequestLimiter>,
    ) {
        self.progress.set_phase("Collecting");
        self.progress.set_determinate(Box::new(move || {
            let (total, completed) = counters.snapshot();
            let (waiting, waiting_line) = pending.snapshot();
            let queued = limiter.queued_count();
            let resource = plural(total, "resource");
            let package = plural(package_count_u64, "package");
            let mut suffix = String::new();
            if waiting > 0 || queued > 0 {
                suffix.push_str(" done");
            }
            if waiting > 0 {
                write!(suffix, ", {waiting} waiting for analysis").expect("writing to String cannot fail");
            }
            if queued > 0 {
                write!(suffix, ", {queued} queued").expect("writing to String cannot fail");
            }
            let summary = format!("loading facts for {package_count} {package} ({completed}/{total} {resource}{suffix})");
            if waiting > 0
                && let Some(waiting_line) = waiting_line
            {
                (total, completed, format!("{summary}\n{waiting_line}"))
            } else {
                (total, completed, summary)
            }
        }));
    }

    /// Combines catalog and dynamic results into the report model for one target.
    fn assemble_facts(
        found: FoundVersion,
        code_result: &StatusEnvelope<CodePayload>,
        docs_result: &StatusEnvelope<DocsPayload>,
        repo_facts: Option<&RepositoryFacts>,
    ) -> Result<CrateFacts> {
        let FoundVersion {
            reference,
            crate_data,
            version_data,
            version,
            spec,
        } = found;
        let code_data = code_result
            .data()
            .map(|payload| CodeData {
                source_files_analyzed: payload.source_files_analyzed,
                source_files_with_errors: payload.source_files_with_errors,
                production_lines: payload.production_lines,
                test_lines: payload.test_lines,
                comment_lines: payload.comment_lines,
                unsafe_count: payload.unsafe_count,
                example_count: payload.example_count,
            })
            .map_or_else(unavailable, ProviderResult::Found);
        let docs_data = docs_result
            .data()
            .map(|payload| DocsData {
                metrics: DocsMetrics {
                    doc_coverage_percentage: payload.doc_coverage_percentage,
                    public_api_elements: payload.public_api_elements,
                    undocumented_elements: payload.undocumented_elements,
                    examples_in_docs: payload.examples_in_docs,
                    has_crate_level_docs: payload.has_crate_level_docs,
                    broken_doc_links: payload.broken_doc_links,
                },
            })
            .map_or_else(unavailable, ProviderResult::Found);

        let (git_data, hosting_data, coverage_data) = repo_facts.map_or_else(
            || (unavailable(), unavailable(), unavailable()),
            |facts| (facts.git.clone(), facts.hosting.clone(), facts.coverage.clone()),
        );
        let total_advisories = AdvisoryCounts::from(crate_data.total_advisories.clone());
        Ok(CrateFacts {
            crate_spec: match version_data.repo_spec {
                Some(ref repo) => CrateSpec::from_arcs_with_repo(reference.name_arc(), version, repo.clone()),
                None => spec,
            },
            crates_data: ProviderResult::Found(combine_catalog(crate_data, &version_data)?),
            hosting_data,
            advisory_data: ProviderResult::Found(AdvisoryData {
                per_version: AdvisoryCounts::from(version_data.advisories),
                total: total_advisories,
            }),
            code_data,
            git_data,
            coverage_data,
            docs_data,
        })
    }

    /// Fetches and converts the three dynamic fact resources for one repository.
    async fn repository_facts(
        &self,
        repo: &RepoSpec,
        stopwatch: &Stopwatch,
        counters: &ProgressCounters,
        pending: &PendingTracker,
    ) -> Result<RepositoryFacts> {
        let git_path = git_url_path(repo);
        let hosting_path = hosting_url_path(repo);
        let coverage_path = coverage_url_path(repo);
        let git_label = repo_resource_label(repo, "git");
        let hosting_label = repo_resource_label(repo, "hosting");
        let coverage_label = repo_resource_label(repo, "coverage");
        let (git, hosting, coverage) = tokio::try_join!(
            self.fetch_dynamic::<GitPayload>(&git_path, &git_label, stopwatch, counters, pending),
            self.fetch_dynamic::<HostingPayload>(&hosting_path, &hosting_label, stopwatch, counters, pending),
            self.fetch_dynamic::<CoveragePayload>(&coverage_path, &coverage_label, stopwatch, counters, pending),
        )?;

        Ok(RepositoryFacts {
            git: git
                .data()
                .map(|payload| -> Result<GitData> {
                    Ok(GitData {
                        workflows_detected: payload.workflows_detected,
                        miri_detected: payload.miri_detected,
                        clippy_detected: payload.clippy_detected,
                        contributors: payload.contributors,
                        commits_last_90_days: payload.commits_last_90_days,
                        commits_last_180_days: payload.commits_last_180_days,
                        commits_last_365_days: payload.commits_last_365_days,
                        commit_count: payload.commit_count,
                        first_commit_at: timestamp(payload.first_commit_at, "git first_commit_at")?,
                        last_commit_at: timestamp(payload.last_commit_at, "git last_commit_at")?,
                    })
                })
                .transpose()?
                .map_or_else(unavailable, ProviderResult::Found),
            hosting: hosting
                .data()
                .map(|payload| -> Result<HostingData> {
                    hosting_data_from_payload_at(payload, &self.bug_labels, timestamp(payload.collected_at, "hosting collected_at")?)
                })
                .transpose()?
                .map_or_else(unavailable, ProviderResult::Found),
            coverage: coverage
                .data()
                .map(|payload| CoverageData {
                    code_coverage_percentage: payload.code_coverage_percentage,
                })
                .map_or_else(unavailable, ProviderResult::Found),
        })
    }

    async fn crate_catalog(
        &self,
        name: &str,
        stopwatch: &Stopwatch,
        requests: CatalogMemo,
        counters: &ProgressCounters,
    ) -> Result<Arc<StatusEnvelope<CrateCatalogPayload>>> {
        let cell = {
            let mut requests = requests.lock().expect("catalog memo lock is not poisoned");
            Arc::clone(requests.entry(Arc::from(name)).or_default())
        };
        match cell
            .get_or_init(|| async {
                let path = crate_url_path(name);
                let result = self.fetch_terminal(&path, stopwatch, None).await.map(Arc::new);
                // One memoized crate lookup advances the shared progress counter exactly once.
                counters.inc_completed();
                result
            })
            .await
        {
            Ok(envelope) => Ok(Arc::clone(envelope)),
            Err(error) => Err(app_err!("{error:#}")),
        }
    }

    /// Returns the shared facts for a repository while issuing each resource only once.
    async fn repository_facts_memo(
        &self,
        repo: RepoSpec,
        stopwatch: &Stopwatch,
        requests: RepoMemo,
        counters: &ProgressCounters,
        pending: &PendingTracker,
    ) -> Result<Arc<RepositoryFacts>> {
        let cell = {
            let mut requests = requests
                .lock()
                .expect("repository memo remains unpoisoned because it only inserts shared request cells");
            Arc::clone(requests.entry(repo.clone()).or_insert_with(|| {
                // Repository dynamic work contributes three resources when its memo entry is first created.
                counters.add_total(3);
                Arc::new(OnceCell::new())
            }))
        };
        match cell
            .get_or_init(|| async { self.repository_facts(&repo, stopwatch, counters, pending).await.map(Arc::new) })
            .await
        {
            Ok(facts) => Ok(Arc::clone(facts)),
            Err(error) => Err(app_err!("{error:#}")),
        }
    }

    async fn fetch_dynamic<T>(
        &self,
        path: &str,
        label: &str,
        stopwatch: &Stopwatch,
        counters: &ProgressCounters,
        pending: &PendingTracker,
    ) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        let envelope = self.fetch_with_polling(path, label, stopwatch, Some(pending)).await?;
        counters.inc_completed();
        Ok(envelope)
    }

    async fn fetch_terminal<T>(&self, path: &str, stopwatch: &Stopwatch, pending: Option<&PendingTracker>) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        self.fetch_with_polling(path, path, stopwatch, pending).await
    }

    async fn fetch_with_polling<T>(
        &self,
        path: &str,
        label: &str,
        stopwatch: &Stopwatch,
        pending: Option<&PendingTracker>,
    ) -> Result<StatusEnvelope<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        let url = self
            .backend_url
            .join(path)
            .into_app_err_with(|| format!("building Fact Service URL for '{path}'"))?;
        let mut pending_guard: Option<PendingRequest<'_>> = None;
        let mut is_retry = false;
        loop {
            if let Some(pending) = pending
                && let Some(guard) = pending_guard.as_ref()
                && let Some(id) = guard.id
            {
                pending.mark_retrying(id);
            }

            let bytes = self
                .retry_transient(stopwatch, is_retry, &url, || async {
                    let response = self
                        .http
                        .request(fetch::Method::GET, url.as_str())
                        .header(ACCEPT.as_str(), "application/json")
                        .fetch()
                        .await
                        .map_err(|error| RequestAttemptError::transport(&url, "request", &error))?;
                    if response.status() != StatusCode::OK {
                        return Err(RequestAttemptError::response(&url, response.status(), response.headers()));
                    }
                    response
                        .into_body()
                        .into_bytes()
                        .timeout(&self.clock, ATTEMPT_TIMEOUT)
                        .await
                        .map_err(|cause| RequestAttemptError::Transient {
                            error: app_err!("Fact Service response read timed out for '{url}': {cause}"),
                            retry_after: None,
                        })?
                        .map(|body| body.to_bytes().to_vec())
                        .map_err(|error| RequestAttemptError::transport(&url, "response read", &error))
                })
                .await?;
            let envelope: StatusEnvelope<T> =
                serde_json::from_slice(&bytes).into_app_err_with(|| format!("decoding Fact Service response from '{url}'"))?;
            if let StatusEnvelope::Pending { retry_after_seconds, .. } = envelope {
                let Some(pending) = pending else {
                    return Err(app_err!("catalog Fact Service URL '{url}' returned an invalid pending response"));
                };
                let retry_after = Duration::from_secs(u64::from(retry_after_seconds)).max(POLL_INTERVAL_MIN);
                if let Some(guard) = pending_guard.as_mut() {
                    guard.id = Some(pending.mark_pending(guard.id, label, retry_after));
                } else {
                    pending_guard = Some(PendingRequest::new(pending, label, retry_after));
                }
                if let Some(remaining) = self.remaining_timeout(stopwatch)?
                    && retry_after >= remaining
                {
                    return self.timeout_error();
                }
                self.clock.delay(retry_after).await;
                is_retry = true;
                if let Some(guard) = pending_guard.as_ref()
                    && let Some(id) = guard.id
                {
                    pending.mark_queued(id);
                }
            } else {
                return Ok(envelope);
            }
        }
    }

    /// Retries one request while keeping limiter admission and backoff in a single CLI-owned schedule.
    async fn retry_transient<T, F, Fut>(&self, stopwatch: &Stopwatch, is_retry: bool, url: &Url, mut operation: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = std::result::Result<T, RequestAttemptError>>,
    {
        let mut attempt = 0;
        loop {
            let acquire = self.limiter.acquire(is_retry || attempt > 0);
            let permit = match self.remaining_timeout(stopwatch)? {
                Some(remaining) => acquire
                    .timeout(&self.clock, remaining)
                    .await
                    .map_err(|cause| app_err!("Fact Service retrieval timed out: {cause}"))?,
                None => acquire.await,
            };
            let result = match self.remaining_timeout(stopwatch)? {
                Some(remaining) => {
                    if let Ok(result) = operation().timeout(&self.clock, remaining).await {
                        result
                    } else {
                        drop(permit);
                        return self.timeout_error();
                    }
                }
                None => operation().await,
            };
            drop(permit);
            match result {
                Ok(value) => return Ok(value),
                Err(RequestAttemptError::Transient { error, retry_after }) => {
                    let Some(schedule_delay) = TRANSIENT_RETRY_DELAYS.get(attempt).copied() else {
                        return Err(app_err!(
                            "Fact Service request for '{url}' failed after {} attempts: {error:#}",
                            attempt + 1
                        ));
                    };
                    let delay = retry_after.unwrap_or(schedule_delay).clamp(schedule_delay, MAX_RETRY_AFTER);
                    if let Some(remaining) = self.remaining_timeout(stopwatch)?
                        && delay >= remaining
                    {
                        return self.timeout_error();
                    }
                    log::warn!(
                        "Fact Service request for '{url}' attempt {} failed transiently; retrying in {delay:?}: {error:#}",
                        attempt + 1
                    );
                    self.clock.delay(delay).await;
                    attempt = attempt.checked_add(1).expect("the bounded retry schedule cannot exhaust usize");
                }
                Err(RequestAttemptError::Permanent(error)) => return Err(error),
            }
        }
    }

    fn remaining_timeout(&self, stopwatch: &Stopwatch) -> Result<Option<Duration>> {
        match self.wait_timeout {
            None => Ok(None),
            Some(limit) => limit.checked_sub(stopwatch.elapsed()).map(Some).ok_or_else(|| {
                app_err!(
                    "Fact Service retrieval timed out after {} seconds while waiting for pending data",
                    limit.as_secs()
                )
            }),
        }
    }

    fn timeout_error<T>(&self) -> Result<T> {
        let limit = self
            .wait_timeout
            .expect("a timeout error is only created when a timeout is configured");
        Err(app_err!(
            "Fact Service retrieval timed out after {} seconds while waiting for pending data",
            limit.as_secs()
        ))
    }
}

/// Preserves progress cleanup for every return path from a collection operation.
struct ProgressCompletion<'a> {
    progress: &'a dyn Progress,
}

impl<'a> ProgressCompletion<'a> {
    /// Starts progress cleanup without changing the reporter's phase.
    fn new(progress: &'a dyn Progress) -> Self {
        Self { progress }
    }
}

impl Drop for ProgressCompletion<'_> {
    fn drop(&mut self) {
        self.progress.done();
    }
}

/// Tracks each polling request so progress can show its age and retry state.
struct PendingTracker {
    /// Supplies deterministic elapsed time shared by every pending entry.
    stopwatch: Stopwatch,
    /// Serializes request-state updates with consistent progress snapshots.
    state: Mutex<PendingTrackerState>,
}

impl PendingTracker {
    /// Creates an empty tracker whose elapsed time follows the collector clock.
    fn new(clock: &Clock) -> Self {
        Self {
            stopwatch: clock.stopwatch(),
            state: Mutex::new(PendingTrackerState {
                next_id: 0,
                entries: Vec::new(),
            }),
        }
    }

    /// Records a sleeping request and preserves its original pending age across retries.
    fn mark_pending(&self, existing_id: Option<u64>, label: &str, retry_after: Duration) -> u64 {
        let mut state = self.state.lock().expect("pending tracker lock is not poisoned");
        let now = self.stopwatch.elapsed();
        if let Some(id) = existing_id
            && let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == id)
        {
            label.clone_into(&mut entry.label);
            entry.retry_state = RetryState::Sleeping(now.saturating_add(retry_after));
            return id;
        }

        let id = state.next_id;
        state.next_id = state.next_id.checked_add(1).expect("pending request identifiers fit in u64");
        state.entries.push(PendingEntry {
            id,
            label: label.to_owned(),
            first_pending_at: now,
            retry_state: RetryState::Sleeping(now.saturating_add(retry_after)),
        });
        id
    }

    /// Marks a delayed retry as waiting for request admission.
    fn mark_queued(&self, id: u64) {
        let mut state = self.state.lock().expect("pending tracker lock is not poisoned");
        if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == id) {
            entry.retry_state = RetryState::Queued;
        }
    }

    /// Marks the request as performing the retry HTTP operation.
    fn mark_retrying(&self, id: u64) {
        let mut state = self.state.lock().expect("pending tracker lock is not poisoned");
        if let Some(entry) = state.entries.iter_mut().find(|entry| entry.id == id) {
            entry.retry_state = RetryState::InFlight;
        }
    }

    /// Removes a terminal or cancelled request from the progress display.
    fn remove(&self, id: u64) {
        let mut state = self.state.lock().expect("pending tracker lock is not poisoned");
        if let Some(index) = state.entries.iter().position(|entry| entry.id == id) {
            state.entries.swap_remove(index);
        }
    }

    /// Formats the oldest pending requests and the current retry countdowns.
    fn snapshot(&self) -> (u64, Option<String>) {
        let state = self.state.lock().expect("pending tracker lock is not poisoned");
        if state.entries.is_empty() {
            return (0, None);
        }

        let count = u64::try_from(state.entries.len()).expect("the number of pending requests fits in u64");
        let now = self.stopwatch.elapsed();
        let mut entries = state.entries.iter().collect::<Vec<_>>();
        entries.sort_unstable_by(|left, right| {
            (left.first_pending_at, &left.label, left.id).cmp(&(right.first_pending_at, &right.label, right.id))
        });
        let displayed = entries
            .iter()
            .take(MAX_DISPLAYED_PENDING)
            .map(|entry| match entry.retry_state {
                RetryState::Sleeping(next_retry_at) => {
                    let remaining = next_retry_at.saturating_sub(now);
                    let seconds = remaining.as_secs().saturating_add(u64::from(remaining.subsec_nanos() > 0));
                    if seconds == 0 {
                        format!("{} (now)", entry.label)
                    } else {
                        format!("{} ({seconds}s)", entry.label)
                    }
                }
                RetryState::Queued => format!("{} (queued)", entry.label),
                RetryState::InFlight => format!("{} (now)", entry.label),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let extra = state.entries.len().saturating_sub(MAX_DISPLAYED_PENDING);
        let line = if extra == 0 {
            format!("Waiting on {displayed}")
        } else {
            format!("Waiting on {displayed} and {extra} {}", if extra == 1 { "other" } else { "others" })
        };
        (count, Some(line))
    }
}

/// Owns mutable pending entries behind the tracker's nonblocking progress lock.
struct PendingTrackerState {
    /// Identity assigned to the next request that enters the pending state.
    next_id: u64,
    /// Active pending requests, retained only until their polling guards leave scope.
    entries: Vec<PendingEntry>,
}

/// Captures the stable identity, age, and retry state of one pending resource.
struct PendingEntry {
    /// Stable request identity used to update and remove the same entry.
    id: u64,
    /// Human-readable resource identity displayed in progress output.
    label: String,
    /// Time of the first pending response, preserved while the request retries.
    first_pending_at: Duration,
    /// Current retry phase shown in progress output.
    retry_state: RetryState,
}

/// Describes where a pending resource is in the retry lifecycle.
#[derive(Clone, Copy)]
enum RetryState {
    /// The resource waits until its next retry deadline.
    Sleeping(Duration),
    /// The retry deadline elapsed and the request waits for limiter admission.
    Queued,
    /// The request has a permit and is performing the retry operation.
    InFlight,
}

/// Removes one pending request from progress when its polling future leaves scope.
struct PendingRequest<'a> {
    /// Shared state that remains owned by the collector while this request polls.
    tracker: &'a PendingTracker,
    /// Existing entry identity, present after the request first becomes pending.
    id: Option<u64>,
}

impl<'a> PendingRequest<'a> {
    /// Marks a request as pending until this guard leaves the polling loop.
    fn new(tracker: &'a PendingTracker, label: &str, retry_after: Duration) -> Self {
        let id = tracker.mark_pending(None, label, retry_after);
        Self { tracker, id: Some(id) }
    }
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.tracker.remove(id);
        }
    }
}

/// Contains the catalog payloads needed to issue and assemble dynamic requests.
struct FoundVersion {
    reference: CrateRef,
    crate_data: CrateCatalogPayload,
    version_data: VersionCatalogPayload,
    version: Arc<Version>,
    spec: CrateSpec,
}

#[derive(Debug)]
struct RepositoryFacts {
    git: ProviderResult<GitData>,
    hosting: ProviderResult<HostingData>,
    coverage: ProviderResult<CoverageData>,
}

fn combine_catalog(crate_data: CrateCatalogPayload, version_data: &VersionCatalogPayload) -> Result<CratesData> {
    let overall = CrateOverallData {
        created_at: timestamp(crate_data.created_at, "crate created_at")?,
        updated_at: timestamp(crate_data.updated_at, "crate updated_at")?,
        repository: crate_data
            .repository
            .as_deref()
            .map(Url::parse)
            .transpose()
            .into_app_err("parsing catalog repository URL")?,
        categories: crate_data.categories.into_iter().map(CompactString::from).collect(),
        keywords: crate_data.keywords.into_iter().map(CompactString::from).collect(),
        owners: crate_data
            .owners
            .into_iter()
            .map(|owner| Owner {
                login: CompactString::from(owner.login),
                kind: match owner.kind {
                    OwnerPayloadKind::User => OwnerKind::User,
                    OwnerPayloadKind::Team => OwnerKind::Team,
                },
                name: owner.name.map(CompactString::from),
            })
            .collect(),
        monthly_downloads: monthly_downloads(crate_data.monthly_downloads)?,
        downloads: crate_data.downloads,
        dependents: crate_data.dependents,
        versions_last_90_days: crate_data.versions_last_90_days,
        versions_last_180_days: crate_data.versions_last_180_days,
        versions_last_365_days: crate_data.versions_last_365_days,
    };
    let version = CrateVersionData {
        description: CompactString::from(version_data.description.clone()),
        homepage: version_data
            .homepage
            .as_deref()
            .map(Url::parse)
            .transpose()
            .into_app_err("parsing catalog homepage URL")?,
        documentation: version_data
            .documentation
            .as_deref()
            .map(Url::parse)
            .transpose()
            .into_app_err("parsing catalog documentation URL")?,
        license: CompactString::from(version_data.license.clone()),
        rust_version: CompactString::from(version_data.rust_version.clone()),
        edition: version_data.edition.as_deref().map(parse_edition).transpose()?.flatten(),
        features: version_data
            .features
            .iter()
            .map(|(name, values)| {
                (
                    CompactString::from(name.clone()),
                    values.iter().cloned().map(CompactString::from).collect(),
                )
            })
            .collect(),
        created_at: timestamp(version_data.created_at, "version created_at")?,
        updated_at: timestamp(version_data.updated_at, "version updated_at")?,
        yanked: version_data.yanked,
        downloads: version_data.downloads,
        monthly_downloads: monthly_downloads(version_data.monthly_downloads.clone())?,
    };
    Ok(CratesData::new(version, overall))
}

/// Converts protocol civil months into dates anchored at each month's first day.
fn monthly_downloads(values: Vec<cargo_aprz_protocol::MonthlyDownloadsPayload>) -> Result<Vec<(Date, u64)>> {
    values
        .into_iter()
        .map(|value| {
            if value.month.len() != 7 || value.month.as_bytes().get(4) != Some(&b'-') {
                return Err(app_err!("parsing catalog download month '{}'", value.month));
            }
            let date = format!("{}-01", value.month)
                .parse::<Date>()
                .into_app_err_with(|| format!("parsing catalog download month '{}'", value.month))?;
            Ok((date, value.downloads))
        })
        .collect()
}

fn timestamp(seconds: i64, field: &'static str) -> Result<Timestamp> {
    Timestamp::from_second(seconds).into_app_err_with(|| format!("parsing catalog {field}"))
}

fn parse_edition(value: &str) -> Result<Option<RustEdition>> {
    Ok(Some(match value {
        "2015" => RustEdition::Edition2015,
        "2018" => RustEdition::Edition2018,
        "2021" => RustEdition::Edition2021,
        "2024" => RustEdition::Edition2024,
        "unknown" => RustEdition::Unknown,
        _ => return Err(app_err!("catalog edition '{value}' is not supported")),
    }))
}

fn unavailable<T>() -> ProviderResult<T> {
    ProviderResult::Unavailable
}

fn missing_crate(reference: &CrateRef, result: ProviderResult<CratesData>) -> CrateFacts {
    let spec = reference
        .to_spec()
        .unwrap_or_else(|| CrateSpec::from_arcs(reference.name_arc(), Arc::new(Version::new(0, 0, 0))));
    CrateFacts {
        crate_spec: spec,
        crates_data: result,
        hosting_data: unavailable(),
        advisory_data: unavailable(),
        code_data: unavailable(),
        git_data: unavailable(),
        coverage_data: unavailable(),
        docs_data: unavailable(),
    }
}

fn missing_version(spec: CrateSpec) -> CrateFacts {
    CrateFacts {
        crate_spec: spec,
        crates_data: ProviderResult::VersionNotFound,
        hosting_data: unavailable(),
        advisory_data: unavailable(),
        code_data: unavailable(),
        git_data: unavailable(),
        coverage_data: unavailable(),
        docs_data: unavailable(),
    }
}

fn deduplicate(crate_refs: &[CrateRef]) -> Vec<CrateRef> {
    let mut seen = HashSet::default();
    crate_refs
        .iter()
        .filter(|reference| seen.insert((*reference).clone()))
        .cloned()
        .collect()
}

/// Chooses the singular or suffixed plural form for progress text.
fn plural(count: u64, singular: &str) -> String {
    if count == 1 { singular.to_owned() } else { format!("{singular}s") }
}

/// Reports whether a formatted error chain identifies a retryable HTTP/2 reset.
fn is_retryable_http2_error(error: &dyn Display) -> bool {
    let chain = format!("{error:#}").to_ascii_lowercase();
    chain.contains("refused stream")
        || chain.contains("refused_stream")
        || chain.contains("no_error")
        || chain.contains("not a result of an error")
}

/// Produces concise transport text by removing repeated causes and naming HTTP/2 resets.
fn format_transport_error(error: &dyn Display) -> String {
    let translated = format!("{error:#}")
        .replace(
            "connection error received: not a result of an error",
            "HTTP/2 connection closed by server (GOAWAY / NO_ERROR)",
        )
        .replace(
            "stream error received: refused stream before processing any application logic",
            "HTTP/2 stream refused by server (REFUSED_STREAM)",
        )
        .replace(
            "refused stream before processing any application logic",
            "HTTP/2 stream refused by server (REFUSED_STREAM)",
        );

    let mut lines = Vec::new();
    let mut previous_cause = None;
    for line in translated.lines() {
        let trimmed = line.trim_start();
        let cause = trimmed
            .split_once(':')
            .and_then(|(kind, message)| kind.eq_ignore_ascii_case("caused by").then(|| message.trim()));

        if cause.is_some_and(|message| previous_cause == Some(message)) {
            continue;
        }
        if cause.is_some() {
            previous_cause = cause;
        } else if !line.trim().is_empty() {
            previous_cause = None;
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// Extracts a numeric `Retry-After` hint from statuses whose response time guidance is meaningful.
fn retry_after_delay(status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
    if status != StatusCode::TOO_MANY_REQUESTS && status != StatusCode::SERVICE_UNAVAILABLE {
        return None;
    }
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Formats a repository resource label without repeating equal owner and repository names.
fn repo_resource_label(repo: &RepoSpec, kind: &str) -> String {
    if repo.owner().eq_ignore_ascii_case(repo.repo()) {
        format!("{}/{kind}", repo.repo())
    } else {
        format!("{}/{}/{kind}", repo.owner(), repo.repo())
    }
}

#[cfg(test)]
mod tests {
    use core::future::ready;
    use core::time::Duration;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use cargo_aprz_protocol::{
        AdvisoryCountsPayload, CodePayload, CoveragePayload, CrateCatalogPayload, DocsPayload, GitPayload, HostingPayload,
        MonthlyDownloadsPayload, OwnerPayload, OwnerPayloadKind, RepoSpec, StatusEnvelope, VersionCatalogPayload,
    };
    use ohno::IntoAppError;
    use tick::ClockControl;
    use url::Url;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        BugLabelMatcher, Collector, CrateRef, PendingRequest, PendingTracker, Progress, RequestAttemptError, RequestLimiter,
        format_transport_error, is_retryable_http2_error, monthly_downloads, repo_resource_label,
    };

    type ProgressCallback = Arc<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>;

    /// Records the latest dynamic progress callback for deterministic tests.
    #[derive(Clone)]
    struct TestProgress {
        state: Arc<Mutex<TestProgressState>>,
    }

    /// Holds the active callback separately from the final rendered message.
    #[derive(Default)]
    struct TestProgressState {
        phase: String,
        callback: Option<ProgressCallback>,
        final_message: Option<String>,
    }

    impl TestProgress {
        /// Creates an empty recorder for one collector run.
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(TestProgressState::default())),
            }
        }

        /// Renders the currently selected phase's live progress message.
        fn live_message(&self) -> Option<String> {
            let state = self.state.lock().expect("progress state lock is not poisoned");
            state.callback.as_ref().map(|callback| callback().2)
        }

        /// Returns the current determinate progress pair.
        fn live_counts(&self) -> Option<(u64, u64)> {
            let state = self.state.lock().expect("progress state lock is not poisoned");
            state.callback.as_ref().map(|callback| {
                let (total, completed, _) = callback();
                (total, completed)
            })
        }

        /// Returns the message captured when the collector completed.
        fn final_message(&self) -> Option<String> {
            self.state
                .lock()
                .expect("progress state lock is not poisoned")
                .final_message
                .clone()
        }
    }

    impl Progress for TestProgress {
        fn set_phase(&self, phase: &str) {
            let mut state = self.state.lock().expect("progress state lock is not poisoned");
            phase.clone_into(&mut state.phase);
            state.callback = None;
        }

        fn set_determinate(&self, callback: Box<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>) {
            self.state.lock().expect("progress state lock is not poisoned").callback = Some(Arc::from(callback));
        }

        fn set_indeterminate(&self, _callback: Box<dyn Fn() -> String + Send + Sync + 'static>) {}

        fn println(&self, _message: &str) {}

        fn done(&self) {
            let mut state = self.state.lock().expect("progress state lock is not poisoned");
            state.final_message = state.callback.as_ref().map(|callback| callback().2);
        }
    }

    async fn wait_for_queued(limiter: &RequestLimiter, expected: u64) {
        for _ in 0..100 {
            if limiter.queued_count() == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(limiter.queued_count(), expected);
    }

    async fn wait_for_request_count(server: &MockServer, path_value: &str, expected: usize) {
        for _ in 0..1_000 {
            let requests = server.received_requests().await.expect("wiremock request recording is enabled");
            if requests.iter().filter(|request| request.url.path() == path_value).count() == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        let requests = server.received_requests().await.expect("wiremock request recording is enabled");
        assert_eq!(requests.iter().filter(|request| request.url.path() == path_value).count(), expected);
    }

    async fn wait_for_attempts(attempts: &AtomicUsize, expected: usize) {
        for _ in 0..1_000 {
            if attempts.load(Ordering::Relaxed) == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(attempts.load(Ordering::Relaxed), expected);
    }

    #[test]
    fn retryable_http2_error_matches_known_transport_resets_case_insensitively() {
        let chained = std::result::Result::<(), std::io::Error>::Err(std::io::Error::other("REFUSED_STREAM from h2"))
            .into_app_err_with(|| "requesting Fact Service URL")
            .expect_err("the fixture is an error");

        assert!(is_retryable_http2_error(&chained));
        assert!(is_retryable_http2_error(&ohno::app_err!("transport reported Refused Stream")));
        assert!(is_retryable_http2_error(&ohno::app_err!(
            "connection error received: GOAWAY NO_ERROR"
        )));
        assert!(is_retryable_http2_error(&ohno::app_err!("http2 error: not a result of an error")));
        assert!(!is_retryable_http2_error(&ohno::app_err!(
            "http2 error: connection error received: GOAWAY PROTOCOL_ERROR"
        )));
        assert!(!is_retryable_http2_error(&ohno::app_err!("connection reset by peer")));
    }

    #[test]
    fn transport_error_deduplicates_causes_and_translates_http2_resets() {
        let error = "transport failed\ncaused by: client error (SendRequest)\ncaused by: client error (SendRequest)\ncaused by: connection error received: not a result of an error";

        assert_eq!(
            format_transport_error(&error),
            "transport failed\ncaused by: client error (SendRequest)\ncaused by: HTTP/2 connection closed by server (GOAWAY / NO_ERROR)"
        );
        assert_eq!(format_transport_error(&"connection reset by peer"), "connection reset by peer");
    }

    #[tokio::test]
    async fn transient_errors_retry_with_exponential_backoff_and_succeed() {
        let control = ClockControl::new();
        let collector = Collector::new_with_clock(
            Url::parse("http://127.0.0.1/").expect("loopback URL is valid"),
            None,
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
            &control.to_clock(),
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let task_attempts = Arc::clone(&attempts);
        let task = tokio::spawn(async move {
            let stopwatch = collector.clock.stopwatch();
            let url = Url::parse("http://127.0.0.1/retry").expect("loopback URL is valid");
            collector
                .retry_transient(&stopwatch, false, &url, || {
                    let attempt = task_attempts.fetch_add(1, Ordering::Relaxed);
                    ready(if attempt < 2 {
                        Err(RequestAttemptError::Transient {
                            error: ohno::app_err!("upstream reset the request"),
                            retry_after: None,
                        })
                    } else {
                        Ok(42)
                    })
                })
                .await
        });

        wait_for_attempts(&attempts, 1).await;
        control.advance(Duration::from_secs(2));
        wait_for_attempts(&attempts, 2).await;
        control.advance(Duration::from_secs(4));
        assert_eq!(
            task.await.expect("retry task completes").expect("the transient responses recover"),
            42
        );
    }

    #[tokio::test]
    async fn exhausted_transient_retries_surface_underlying_cause() {
        let control = ClockControl::new();
        let collector = Collector::new_with_clock(
            Url::parse("http://127.0.0.1/").expect("loopback URL is valid"),
            None,
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
            &control.to_clock(),
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let task_attempts = Arc::clone(&attempts);
        let task = tokio::spawn(async move {
            let stopwatch = collector.clock.stopwatch();
            let url = Url::parse("http://127.0.0.1/retry").expect("loopback URL is valid");
            collector
                .retry_transient(&stopwatch, false, &url, || {
                    task_attempts.fetch_add(1, Ordering::Relaxed);
                    ready(Err::<u8, _>(RequestAttemptError::Transient {
                        error: ohno::app_err!("upstream returned HTTP 503"),
                        retry_after: None,
                    }))
                })
                .await
        });

        for (attempt, delay) in super::TRANSIENT_RETRY_DELAYS.into_iter().enumerate() {
            wait_for_attempts(&attempts, attempt + 1).await;
            control.advance(delay);
        }
        wait_for_attempts(&attempts, super::TRANSIENT_RETRY_DELAYS.len() + 1).await;
        let error = task.await.expect("retry task completes").expect_err("all retries fail");
        let message = format!("{error:#}");
        assert!(message.contains("failed after 6 attempts"));
        assert!(message.contains("http://127.0.0.1/retry"));
        assert!(message.contains("HTTP 503"));
    }

    #[tokio::test]
    async fn permanent_4xx_fails_without_retry() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/permanent"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let control = ClockControl::new();
        let clock = control.to_clock();
        let collector = Collector::new_with_clock(
            Url::parse(&server.uri()).expect("wiremock URL is valid"),
            None,
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
            &clock,
        );

        let stopwatch = clock.stopwatch();
        let error = collector
            .fetch_terminal::<CodePayload>("/permanent", &stopwatch, None)
            .await
            .expect_err("a permanent response fails");
        assert!(format!("{error:#}").contains("HTTP 400"));
        wait_for_request_count(&server, "/permanent", 1).await;
    }

    #[tokio::test]
    async fn transient_retry_respects_wait_timeout() {
        let control = ClockControl::new();
        let collector = Collector::new_with_clock(
            Url::parse("http://127.0.0.1/").expect("loopback URL is valid"),
            Some(Duration::from_secs(3)),
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
            &control.to_clock(),
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let task_attempts = Arc::clone(&attempts);
        let task = tokio::spawn(async move {
            let stopwatch = collector.clock.stopwatch();
            let url = Url::parse("http://127.0.0.1/timeout").expect("loopback URL is valid");
            collector
                .retry_transient(&stopwatch, false, &url, || {
                    task_attempts.fetch_add(1, Ordering::Relaxed);
                    ready(Err::<u8, _>(RequestAttemptError::Transient {
                        error: ohno::app_err!("upstream returned HTTP 500"),
                        retry_after: None,
                    }))
                })
                .await
        });

        wait_for_attempts(&attempts, 1).await;
        control.advance(Duration::from_secs(2));
        wait_for_attempts(&attempts, 2).await;
        let error = task
            .await
            .expect("retry task completes")
            .expect_err("the next delay exceeds the deadline");
        assert!(
            format!("{error:#}").contains("Fact Service retrieval timed out after 3 seconds"),
            "the timeout remains a permanent CLI deadline"
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn polling_honors_server_retry_after_above_thirty_seconds() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(31)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(test_code_payload())))
            .mount(&server)
            .await;
        let control = ClockControl::new();
        let clock = control.to_clock();
        let collector = Collector::new_with_clock(
            Url::parse(&server.uri()).expect("wiremock URL is valid"),
            None,
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
            &clock,
        );
        let pending = Arc::new(PendingTracker::new(&clock));
        let task_pending = Arc::clone(&pending);
        let task = tokio::spawn(async move {
            let stopwatch = clock.stopwatch();
            collector
                .fetch_with_polling::<CodePayload>("/poll", "poll", &stopwatch, Some(&task_pending))
                .await
        });

        for _ in 0..1_000 {
            if pending.snapshot().0 == 1 {
                break;
            }
            assert!(!task.is_finished(), "polling finished before entering the pending state");
            tokio::task::yield_now().await;
        }
        assert_eq!(pending.snapshot().0, 1);
        tokio::task::yield_now().await;
        control.advance(Duration::from_secs(30));
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "a server interval above thirty seconds was shortened");
        control.advance(Duration::from_secs(1));
        task.await.expect("polling task completes").expect("polling succeeds");
    }

    #[tokio::test]
    async fn polling_floors_zero_retry_after_at_one_second() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(0)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(test_code_payload())))
            .mount(&server)
            .await;
        let control = ClockControl::new();
        let clock = control.to_clock();
        let collector = Collector::new_with_clock(
            Url::parse(&server.uri()).expect("wiremock URL is valid"),
            None,
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
            &clock,
        );
        let pending = Arc::new(PendingTracker::new(&clock));
        let task_pending = Arc::clone(&pending);
        let task = tokio::spawn(async move {
            let stopwatch = clock.stopwatch();
            collector
                .fetch_with_polling::<CodePayload>("/poll", "poll", &stopwatch, Some(&task_pending))
                .await
        });

        for _ in 0..1_000 {
            if pending.snapshot().0 == 1 {
                break;
            }
            assert!(!task.is_finished(), "polling finished before entering the pending state");
            tokio::task::yield_now().await;
        }
        assert_eq!(pending.snapshot().0, 1);
        tokio::task::yield_now().await;
        control.advance(Duration::from_millis(999));
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "zero retry_after spin-looped before the one-second floor");
        control.advance(Duration::from_millis(1));
        task.await.expect("polling task completes").expect("polling succeeds");
    }

    #[tokio::test]
    async fn limiter_rate_burst_and_steady_refill() {
        let control = ClockControl::new();
        let limiter = RequestLimiter::with_limits(&control.to_clock(), 2, Duration::from_millis(10), 4);
        control.advance(Duration::from_hours(1));

        let first = limiter.acquire(false).await;
        let second = limiter.acquire(false).await;
        let third = tokio::spawn({
            let limiter = Arc::clone(&limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&limiter, 1).await;
        assert!(
            !third.is_finished(),
            "full-bucket idle time is not banked beyond the configured capacity"
        );

        control.advance(Duration::from_millis(9));
        tokio::task::yield_now().await;
        assert!(!third.is_finished(), "a partial refill interval does not create a token");
        control.advance(Duration::from_millis(1));
        let third = third.await.expect("third request receives a refill token");
        drop((first, second, third));

        let fourth = tokio::spawn({
            let limiter = Arc::clone(&limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&limiter, 1).await;
        control.advance(Duration::from_millis(10));
        fourth.await.expect("steady refill releases the queued request");
    }

    #[tokio::test]
    async fn limiter_caps_outstanding_and_releases_on_drop() {
        let control = ClockControl::new();
        let limiter = RequestLimiter::with_limits(&control.to_clock(), 2, Duration::from_secs(1), 1);
        let first = limiter.acquire(false).await;
        let second = tokio::spawn({
            let limiter = Arc::clone(&limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&limiter, 1).await;
        assert!(!second.is_finished(), "the outstanding cap prevents a concurrent request");

        drop(first);
        let second = second.await.expect("dropping a permit releases outstanding capacity");
        assert_eq!(limiter.queued_count(), 0);
        drop(second);
    }

    #[tokio::test]
    async fn limiter_prioritizes_initial_probes_ahead_of_retries_in_fifo_order() {
        let control = ClockControl::new();
        let limiter = RequestLimiter::with_limits(&control.to_clock(), 10, Duration::from_secs(1), 1);
        let occupied = limiter.acquire(false).await;
        let order = Arc::new(Mutex::new(Vec::new()));

        let spawn = |limiter: &Arc<RequestLimiter>, is_retry: bool, name: &'static str| {
            tokio::spawn({
                let limiter = Arc::clone(limiter);
                let order = Arc::clone(&order);
                async move {
                    let permit = limiter.acquire(is_retry).await;
                    order.lock().expect("test order lock is not poisoned").push(name);
                    drop(permit);
                }
            })
        };
        let retry_one = spawn(&limiter, true, "retry-one");
        wait_for_queued(&limiter, 1).await;
        let initial_one = spawn(&limiter, false, "initial-one");
        wait_for_queued(&limiter, 2).await;
        let initial_two = spawn(&limiter, false, "initial-two");
        wait_for_queued(&limiter, 3).await;
        let retry_two = spawn(&limiter, true, "retry-two");
        wait_for_queued(&limiter, 4).await;

        drop(occupied);
        retry_one.await.expect("first retry task completes");
        initial_one.await.expect("first initial task completes");
        initial_two.await.expect("second initial task completes");
        retry_two.await.expect("second retry task completes");
        assert_eq!(
            *order.lock().expect("test order lock is not poisoned"),
            ["initial-one", "initial-two", "retry-one", "retry-two"]
        );
    }

    #[tokio::test]
    async fn limiter_cancellation_decrements_queued_and_hands_off_head() {
        let rate_control = ClockControl::new();
        let rate_limiter = RequestLimiter::with_limits(&rate_control.to_clock(), 1, Duration::from_millis(10), 2);
        let occupied = rate_limiter.acquire(false).await;
        let rate_head = tokio::spawn({
            let limiter = Arc::clone(&rate_limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&rate_limiter, 1).await;
        let rate_follower = tokio::spawn({
            let limiter = Arc::clone(&rate_limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&rate_limiter, 2).await;
        rate_head.abort();
        let Err(rate_cancellation) = rate_head.await else {
            panic!("the cancelled head cannot return a permit");
        };
        assert!(rate_cancellation.is_cancelled());
        assert_eq!(rate_limiter.queued_count(), 1);
        rate_control.advance(Duration::from_millis(10));
        let rate_follower = rate_follower.await.expect("the follower receives the next refill token");
        drop((occupied, rate_follower));

        let outstanding_control = ClockControl::new();
        let outstanding_limiter = RequestLimiter::with_limits(&outstanding_control.to_clock(), 4, Duration::from_secs(1), 1);
        let occupied = outstanding_limiter.acquire(false).await;
        let outstanding_head = tokio::spawn({
            let limiter = Arc::clone(&outstanding_limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&outstanding_limiter, 1).await;
        let outstanding_follower = tokio::spawn({
            let limiter = Arc::clone(&outstanding_limiter);
            async move { limiter.acquire(false).await }
        });
        wait_for_queued(&outstanding_limiter, 2).await;
        outstanding_head.abort();
        let Err(outstanding_cancellation) = outstanding_head.await else {
            panic!("the cancelled head cannot return a permit");
        };
        assert!(outstanding_cancellation.is_cancelled());
        assert_eq!(outstanding_limiter.queued_count(), 1);
        drop(occupied);
        drop(
            outstanding_follower
                .await
                .expect("the follower inherits the released outstanding slot"),
        );
    }

    #[test]
    fn monthly_downloads_accepts_protocol_month() {
        let result = monthly_downloads(vec![MonthlyDownloadsPayload {
            month: "2026-09".to_owned(),
            downloads: 42,
        }])
        .expect("protocol month is valid");

        assert_eq!(result, [(jiff::civil::Date::constant(2026, 9, 1), 42)]);
    }

    #[test]
    fn monthly_downloads_rejects_invalid_month() {
        for invalid in ["2026-9", "2026/09", "2026-13"] {
            let result = monthly_downloads(vec![MonthlyDownloadsPayload {
                month: invalid.to_owned(),
                downloads: 42,
            }]);

            assert!(
                result
                    .expect_err("invalid month is rejected")
                    .to_string()
                    .contains(&format!("parsing catalog download month '{invalid}'"))
            );
        }
    }

    #[test]
    fn pending_snapshot_orders_oldest_entries_and_summarizes_extra_requests() {
        let control = ClockControl::new();
        let tracker = PendingTracker::new(&control.to_clock());
        let first = tracker.mark_pending(None, "zebra/code", Duration::from_secs(10));
        control.advance(Duration::from_secs(1));
        let second = tracker.mark_pending(None, "alpha/docs", Duration::from_secs(10));
        control.advance(Duration::from_secs(1));
        let third = tracker.mark_pending(None, "middle/git", Duration::from_secs(10));
        control.advance(Duration::from_secs(1));
        let fourth = tracker.mark_pending(None, "other/coverage", Duration::from_secs(10));

        let (count, line) = tracker.snapshot();
        assert_eq!(count, 4);
        assert_eq!(
            line.as_deref(),
            Some("Waiting on zebra/code (7s), alpha/docs (8s), middle/git (9s) and 1 other")
        );

        assert_eq!(tracker.mark_pending(Some(first), "zebra/code", Duration::from_secs(10)), first);
        tracker.mark_pending(Some(second), "alpha/docs", Duration::from_secs(10));
        tracker.mark_pending(Some(third), "middle/git", Duration::from_secs(10));
        tracker.mark_pending(Some(fourth), "other/coverage", Duration::from_secs(10));
        tracker.mark_pending(None, "five/code", Duration::from_secs(10));
        tracker.mark_pending(None, "six/code", Duration::from_secs(10));
        let (count, line) = tracker.snapshot();
        assert_eq!(count, 6);
        assert!(
            line.as_deref()
                .unwrap()
                .starts_with("Waiting on zebra/code (10s), alpha/docs (10s), middle/git (10s)")
        );
        assert!(line.unwrap().ends_with("and 3 others"));
    }

    #[test]
    fn pending_snapshot_formats_sleeping_queued_and_in_flight_states() {
        let control = ClockControl::new();
        let tracker = PendingTracker::new(&control.to_clock());
        let id = tracker.mark_pending(None, "serde/code", Duration::from_millis(1_100));

        assert_eq!(tracker.snapshot().1.as_deref(), Some("Waiting on serde/code (2s)"));
        control.advance(Duration::from_millis(100));
        assert_eq!(tracker.snapshot().1.as_deref(), Some("Waiting on serde/code (1s)"));
        control.advance(Duration::from_secs(1));
        assert_eq!(tracker.snapshot().1.as_deref(), Some("Waiting on serde/code (now)"));
        tracker.mark_queued(id);
        assert_eq!(tracker.snapshot().1.as_deref(), Some("Waiting on serde/code (queued)"));
        tracker.mark_retrying(id);
        assert_eq!(tracker.snapshot().1.as_deref(), Some("Waiting on serde/code (now)"));
    }

    #[test]
    fn repo_resource_label_collapses_matching_owner_and_repo() {
        let collapsed = RepoSpec::parse(&Url::parse("https://github.com/Serde/serde").expect("repository URL is valid"))
            .expect("repository specification is valid");
        let distinct = RepoSpec::parse(&Url::parse("https://github.com/rust-lang/cargo").expect("repository URL is valid"))
            .expect("repository specification is valid");

        assert_eq!(repo_resource_label(&collapsed, "git"), "serde/git");
        assert_eq!(repo_resource_label(&distinct, "hosting"), "rust-lang/cargo/hosting");
    }

    #[test]
    fn pending_request_drop_removes_its_entry() {
        let control = ClockControl::new();
        let tracker = PendingTracker::new(&control.to_clock());
        {
            let _guard = PendingRequest::new(&tracker, "serde/code", Duration::from_secs(1));
            assert_eq!(tracker.snapshot().0, 1);
        }
        assert_eq!(tracker.snapshot(), (0, None));
    }

    #[tokio::test]
    async fn collector_progress_uses_deterministic_pending_countdown() {
        let server = MockServer::start().await;
        mount_test_catalog(&server).await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/crates/serde/1.0.0/code"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(3)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/crates/serde/1.0.0/code"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(CodePayload {
                source_files_analyzed: 1,
                source_files_with_errors: 0,
                production_lines: 1,
                test_lines: 0,
                comment_lines: 0,
                unsafe_count: 0,
                example_count: 0,
            })))
            .mount(&server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/crates/serde/1.0.0/docs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(DocsPayload {
                doc_coverage_percentage: 100.0,
                public_api_elements: 1,
                undocumented_elements: 0,
                examples_in_docs: 0,
                has_crate_level_docs: true,
                broken_doc_links: 0,
            })))
            .mount(&server)
            .await;
        let control = ClockControl::new();
        let progress = TestProgress::new();
        let collector = Collector::new_with_clock(
            url::Url::parse(&server.uri()).expect("wiremock URL"),
            None,
            Arc::new(BugLabelMatcher::default()),
            progress.clone(),
            &control.to_clock(),
        );
        let collection = tokio::spawn(async move {
            collector
                .collect(&[CrateRef::new("serde", None)], false)
                .await
                .map(Iterator::collect::<Vec<_>>)
        });

        let initial = loop {
            if let Some(message) = progress.live_message()
                && message.contains("done, 1 waiting for analysis")
                && message.contains("\nWaiting on serde/code (3s)")
            {
                break message;
            }
            assert!(!collection.is_finished(), "collection finished before rendering pending progress");
            tokio::task::yield_now().await;
        };
        assert!(initial.contains("done, 1 waiting for analysis"));
        assert!(initial.contains("\nWaiting on serde/code (3s)"));
        control.advance(Duration::from_secs(1));
        let after_tick = progress.live_message().expect("dynamic progress is active");
        assert!(after_tick.contains("done, 1 waiting for analysis"));
        assert!(after_tick.contains("\nWaiting on serde/code (2s)"));
        control.advance(Duration::from_secs(2));
        let facts = collection.await.expect("collection task completes").expect("collection succeeds");

        assert_eq!(facts.len(), 1);
        let final_message = progress.final_message().expect("completion renders final progress");
        assert!(!final_message.contains('\n'));
        assert!(!final_message.contains("Waiting on"));
    }

    #[tokio::test]
    async fn wave2_launches_before_other_packages_finish_wave1() {
        let server = MockServer::start().await;
        mount_named_crate_catalog(&server, "fast").await;
        mount_named_crate_catalog(&server, "slow").await;
        mount_named_version(&server, "fast", None).await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/crates/slow/1.0.0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<VersionCatalogPayload>::pending(5)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_named_version(&server, "slow", None).await;
        mount_named_code_and_docs(&server, "fast").await;
        mount_named_code_and_docs(&server, "slow").await;

        let control = ClockControl::new();
        let progress = TestProgress::new();
        let collector = Collector::new_with_clock(
            Url::parse(&server.uri()).expect("wiremock URL"),
            None,
            Arc::new(BugLabelMatcher::default()),
            progress.clone(),
            &control.to_clock(),
        );
        let collection = tokio::spawn(async move {
            collector
                .collect(&[CrateRef::new("fast", None), CrateRef::new("slow", None)], false)
                .await
                .map(Iterator::collect::<Vec<_>>)
        });

        loop {
            if let Some((total, completed)) = progress.live_counts()
                && completed >= 3
            {
                assert_eq!(total, 6);
                break;
            }
            assert!(!collection.is_finished(), "collection finished while the slow version was pending");
            tokio::task::yield_now().await;
        }
        loop {
            if let Some((_, completed)) = progress.live_counts()
                && completed >= 5
            {
                break;
            }
            assert!(!collection.is_finished(), "collection finished before the slow version retry");
            tokio::task::yield_now().await;
        }
        let requests = server.received_requests().await.expect("wiremock request recording is enabled");
        assert!(requests.iter().any(|request| request.url.path() == "/v1/crates/fast/1.0.0/code"));

        control.advance(Duration::from_secs(5));
        let facts = collection.await.expect("collection task completes").expect("collection succeeds");
        assert_eq!(
            facts.iter().map(|facts| facts.crate_spec.name()).collect::<Vec<_>>(),
            ["fast", "slow"]
        );
    }

    #[tokio::test]
    async fn shared_repository_requests_are_memoized_during_streaming_launch() {
        let server = MockServer::start().await;
        let repo = RepoSpec::parse(&Url::parse("https://github.com/shared/repository").expect("repository URL is valid"))
            .expect("repository specification is valid");
        for name in ["first", "second"] {
            mount_named_crate_catalog(&server, name).await;
            mount_named_version(&server, name, Some(repo.clone())).await;
            mount_named_code_and_docs(&server, name).await;
        }
        for (resource, payload) in [
            (
                "git",
                serde_json::to_value(StatusEnvelope::ready(GitPayload {
                    contributors: 1,
                    commits_last_90_days: 1,
                    commits_last_180_days: 2,
                    commits_last_365_days: 3,
                    commit_count: 4,
                    first_commit_at: 1,
                    last_commit_at: 2,
                    workflows_detected: true,
                    miri_detected: true,
                    clippy_detected: true,
                }))
                .expect("git fixture serializes"),
            ),
            (
                "hosting",
                serde_json::to_value(StatusEnvelope::ready(HostingPayload {
                    collected_at: 3,
                    stars: 10,
                    forks: 2,
                    subscribers: 1,
                    label_table: Vec::new(),
                    issues: Vec::new(),
                    pull_requests: Vec::new(),
                }))
                .expect("hosting fixture serializes"),
            ),
            (
                "coverage",
                serde_json::to_value(StatusEnvelope::ready(CoveragePayload {
                    code_coverage_percentage: 100.0,
                }))
                .expect("coverage fixture serializes"),
            ),
        ] {
            Mock::given(wiremock::matchers::method("GET"))
                .and(path(format!("/v1/repos/github.com/shared/repository/{resource}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(payload))
                .expect(1)
                .mount(&server)
                .await;
        }

        let collector = Collector::new(
            Url::parse(&server.uri()).expect("wiremock URL"),
            None,
            Arc::new(BugLabelMatcher::default()),
            TestProgress::new(),
        );
        let facts_count = collector
            .collect(&[CrateRef::new("first", None), CrateRef::new("second", None)], false)
            .await
            .expect("shared repository collection succeeds")
            .count();

        assert_eq!(facts_count, 2);
        server.verify().await;
    }

    #[tokio::test]
    async fn fail_fast_collection_does_not_restart_shared_repository_requests() {
        const PACKAGE_COUNT: usize = 31;
        let server = MockServer::start().await;
        let repo = RepoSpec::parse(&Url::parse("https://github.com/shared/repository").expect("repository URL is valid"))
            .expect("repository specification is valid");
        let mut references = Vec::with_capacity(PACKAGE_COUNT);
        for index in 0..PACKAGE_COUNT {
            let name = format!("package-{index:02}");
            references.push(CrateRef::new(name.clone(), None));
            mount_named_crate_catalog(&server, &name).await;
            mount_named_version(&server, &name, Some(repo.clone())).await;
            mount_named_docs(&server, &name).await;
            if index == 0 {
                Mock::given(wiremock::matchers::method("GET"))
                    .and(path(format!("/v1/crates/{name}/1.0.0/code")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(5)))
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
                Mock::given(wiremock::matchers::method("GET"))
                    .and(path(format!("/v1/crates/{name}/1.0.0/code")))
                    .respond_with(ResponseTemplate::new(400))
                    .mount(&server)
                    .await;
            } else {
                mount_named_code(&server, &name).await;
            }
        }
        mount_shared_repository_pending_git(&server).await;

        let control = ClockControl::new();
        let clock = control.to_clock();
        let progress = TestProgress::new();
        let mut collector = Collector::new_with_clock(
            Url::parse(&server.uri()).expect("wiremock URL"),
            None,
            Arc::new(BugLabelMatcher::default()),
            progress.clone(),
            &clock,
        );
        // The regression concerns cancellation, not rate admission; all fixture probes fit in this deterministic bucket.
        collector.limiter = RequestLimiter::with_limits(&clock, 1_000, Duration::from_millis(10), 1_000);
        let collection = tokio::spawn(async move { collector.collect(&references, false).await.map(Iterator::collect::<Vec<_>>) });

        for _ in 0..10_000 {
            let requests = server.received_requests().await.expect("wiremock request recording is enabled");
            let has_git = requests
                .iter()
                .any(|request| request.url.path() == "/v1/repos/github.com/shared/repository/git");
            let has_failing_code = requests
                .iter()
                .any(|request| request.url.path() == "/v1/crates/package-00/1.0.0/code");
            let failing_code_is_sleeping = progress
                .live_message()
                .is_some_and(|message| message.contains("Waiting on package-00/code (5s)"));
            if has_git && has_failing_code && failing_code_is_sleeping {
                break;
            }
            assert!(
                !collection.is_finished(),
                "collection failed before both cancellable requests started"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            progress
                .live_message()
                .is_some_and(|message| message.contains("Waiting on package-00/code (5s)")),
            "the failing code request must be sleeping before the clock advances"
        );
        tokio::task::yield_now().await;
        let requests = server.received_requests().await.expect("wiremock request recording is enabled");
        assert!(
            requests
                .iter()
                .any(|request| request.url.path() == "/v1/repos/github.com/shared/repository/git"),
            "the repository request must start before the failing retry"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.url.path() == "/v1/crates/package-00/1.0.0/code"),
            "the failing code request must start before the clock advances"
        );

        control.advance(Duration::from_secs(5));
        let result = collection.await.expect("collection task completes");
        assert!(result.is_err(), "the failing code retry terminates collection");

        let requests = server.received_requests().await.expect("wiremock request recording is enabled");
        for resource in ["git", "hosting", "coverage"] {
            let path = format!("/v1/repos/github.com/shared/repository/{resource}");
            assert!(
                requests.iter().filter(|request| request.url.path() == path).count() <= 1,
                "{resource} request restarted after a sibling failure"
            );
        }
    }

    /// Mounts catalog selection for a named test crate.
    async fn mount_named_crate_catalog(server: &MockServer, name: &str) {
        Mock::given(wiremock::matchers::method("GET"))
            .and(path(format!("/v1/crates/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(CrateCatalogPayload {
                name: name.to_owned(),
                created_at: 1,
                updated_at: 2,
                repository: None,
                categories: Vec::new(),
                keywords: Vec::new(),
                owners: Vec::new(),
                monthly_downloads: Vec::new(),
                downloads: 1,
                dependents: 1,
                versions_last_90_days: 1,
                versions_last_180_days: 1,
                versions_last_365_days: 1,
                total_advisories: AdvisoryCountsPayload::default(),
                latest_version: "1.0.0".to_owned(),
                catalog_updated_at: 2,
            })))
            .mount(server)
            .await;
    }

    /// Mounts the version catalog for a named test crate.
    async fn mount_named_version(server: &MockServer, name: &str, repo_spec: Option<RepoSpec>) {
        Mock::given(wiremock::matchers::method("GET"))
            .and(path(format!("/v1/crates/{name}/1.0.0")))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(test_version_payload(name, repo_spec))))
            .mount(server)
            .await;
    }

    /// Mounts code and docs resources for a named test crate.
    async fn mount_named_code_and_docs(server: &MockServer, name: &str) {
        mount_named_code(server, name).await;
        mount_named_docs(server, name).await;
    }

    /// Mounts the code resource for a named test crate.
    async fn mount_named_code(server: &MockServer, name: &str) {
        Mock::given(wiremock::matchers::method("GET"))
            .and(path(format!("/v1/crates/{name}/1.0.0/code")))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(test_code_payload())))
            .mount(server)
            .await;
    }

    /// Mounts the docs resource for a named test crate.
    async fn mount_named_docs(server: &MockServer, name: &str) {
        Mock::given(wiremock::matchers::method("GET"))
            .and(path(format!("/v1/crates/{name}/1.0.0/docs")))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(DocsPayload {
                doc_coverage_percentage: 100.0,
                public_api_elements: 1,
                undocumented_elements: 0,
                examples_in_docs: 0,
                has_crate_level_docs: true,
                broken_doc_links: 0,
            })))
            .mount(server)
            .await;
    }

    /// Mounts one shared repository whose git request remains pending during a sibling failure.
    async fn mount_shared_repository_pending_git(server: &MockServer) {
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/repos/github.com/shared/repository/git"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<GitPayload>::pending(60)))
            .up_to_n_times(1)
            .mount(server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/repos/github.com/shared/repository/git"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(GitPayload {
                contributors: 1,
                commits_last_90_days: 1,
                commits_last_180_days: 2,
                commits_last_365_days: 3,
                commit_count: 4,
                first_commit_at: 1,
                last_commit_at: 2,
                workflows_detected: true,
                miri_detected: true,
                clippy_detected: true,
            })))
            .mount(server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/repos/github.com/shared/repository/hosting"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(HostingPayload {
                collected_at: 3,
                stars: 10,
                forks: 2,
                subscribers: 1,
                label_table: Vec::new(),
                issues: Vec::new(),
                pull_requests: Vec::new(),
            })))
            .mount(server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/repos/github.com/shared/repository/coverage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(CoveragePayload {
                code_coverage_percentage: 100.0,
            })))
            .mount(server)
            .await;
    }

    /// Creates a minimal ready code payload for collector tests.
    fn test_code_payload() -> CodePayload {
        CodePayload {
            source_files_analyzed: 1,
            source_files_with_errors: 0,
            production_lines: 1,
            test_lines: 0,
            comment_lines: 0,
            unsafe_count: 0,
            example_count: 0,
        }
    }

    /// Creates version catalog data with the requested repository identity.
    fn test_version_payload(name: &str, repo_spec: Option<RepoSpec>) -> VersionCatalogPayload {
        VersionCatalogPayload {
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            description: "Test crate".to_owned(),
            homepage: None,
            documentation: None,
            license: "MIT".to_owned(),
            rust_version: "1.85".to_owned(),
            edition: Some("2021".to_owned()),
            features: BTreeMap::default(),
            created_at: 1,
            updated_at: 2,
            yanked: false,
            downloads: 1,
            monthly_downloads: Vec::new(),
            advisories: AdvisoryCountsPayload::default(),
            repo_spec,
        }
    }

    /// Mounts the catalog data needed for the pending-progress collector test.
    async fn mount_test_catalog(server: &MockServer) {
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/crates/serde"))
            .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(CrateCatalogPayload {
                name: "serde".to_owned(),
                created_at: 1,
                updated_at: 2,
                repository: None,
                categories: Vec::new(),
                keywords: Vec::new(),
                owners: vec![OwnerPayload {
                    login: "serde-rs".to_owned(),
                    kind: OwnerPayloadKind::Team,
                    name: None,
                }],
                monthly_downloads: Vec::new(),
                downloads: 1_000,
                dependents: 1,
                versions_last_90_days: 1,
                versions_last_180_days: 1,
                versions_last_365_days: 1,
                total_advisories: AdvisoryCountsPayload::default(),
                latest_version: "1.0.0".to_owned(),
                catalog_updated_at: 2,
            })))
            .mount(server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(path("/v1/crates/serde/1.0.0"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(StatusEnvelope::ready(VersionCatalogPayload {
                    name: "serde".to_owned(),
                    version: "1.0.0".to_owned(),
                    description: "Test crate".to_owned(),
                    homepage: None,
                    documentation: None,
                    license: "MIT".to_owned(),
                    rust_version: "1.85".to_owned(),
                    edition: Some("2021".to_owned()),
                    features: BTreeMap::default(),
                    created_at: 1,
                    updated_at: 2,
                    yanked: false,
                    downloads: 1_000,
                    monthly_downloads: Vec::new(),
                    advisories: AdvisoryCountsPayload::default(),
                    repo_spec: None,
                })),
            )
            .mount(server)
            .await;
    }
}
