// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use fetch::http::header::HeaderMap;
use fetch::{HttpClient, HttpResponse, StatusCode};
use tick::Clock;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::storage::FactStore;
use crate::telemetry::{Operation, emit_operation, emit_upstream_rate_limited, emit_upstream_request, sink};

// This bounded fallback prevents immediate repeated requests when an upstream
// omits timing headers and is deliberately identical for every service.
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(60);
const ALL_SERVICES: [UpstreamService; 7] = [
    UpstreamService::Github,
    UpstreamService::Codeberg,
    UpstreamService::Codecov,
    UpstreamService::DocsRs,
    UpstreamService::CratesIo,
    UpstreamService::Rustsec,
    UpstreamService::Git,
];

/// One third-party service whose requests are governed by a shared policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpstreamService {
    /// GitHub hosting APIs.
    Github,
    /// Codeberg hosting APIs.
    Codeberg,
    /// Codecov coverage APIs.
    Codecov,
    /// The docs.rs rustdoc endpoint.
    DocsRs,
    /// crates.io crate distribution endpoints.
    CratesIo,
    /// The `RustSec` advisory database.
    Rustsec,
    /// Git clone transports.
    Git,
}

/// Identifies whether an upstream request consumes reserved service quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrafficClass {
    /// Interactive demand may use the complete upstream quota.
    OnDemand,
    /// Background refreshes must preserve the service's configured reserve.
    Refresh,
}

impl UpstreamService {
    /// Returns the stable storage and diagnostic identifier for this service.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Codeberg => "codeberg",
            Self::Codecov => "codecov",
            Self::DocsRs => "docs_rs",
            Self::CratesIo => "crates_io",
            Self::Rustsec => "rustsec",
            Self::Git => "git",
        }
    }

    /// Returns the approved request policy for this service.
    #[must_use]
    pub const fn policy(self) -> ServicePolicy {
        match self {
            Self::Github => ServicePolicy {
                concurrency: 2,
                spacing: Duration::from_millis(250),
                cooldown: Duration::from_secs(60),
                reserve: 100,
            },
            Self::Codeberg => ServicePolicy {
                concurrency: 2,
                spacing: Duration::from_millis(500),
                cooldown: Duration::from_secs(60),
                reserve: 20,
            },
            Self::Codecov => ServicePolicy {
                concurrency: 2,
                spacing: Duration::from_millis(500),
                cooldown: Duration::from_secs(60),
                reserve: 10,
            },
            Self::DocsRs | Self::Git => ServicePolicy {
                concurrency: 2,
                spacing: Duration::from_millis(500),
                cooldown: Duration::from_secs(60),
                reserve: 0,
            },
            Self::CratesIo => ServicePolicy {
                concurrency: 4,
                spacing: Duration::from_millis(200),
                cooldown: Duration::from_secs(60),
                reserve: 0,
            },
            Self::Rustsec => ServicePolicy {
                concurrency: 1,
                spacing: Duration::from_secs(1),
                cooldown: Duration::from_secs(60),
                reserve: 0,
            },
        }
    }
}

impl fmt::Display for UpstreamService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Approved concurrency, spacing, cooldown, and quota-reserve policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServicePolicy {
    /// Maximum concurrent requests or clones.
    pub concurrency: usize,
    /// Minimum spacing between request starts.
    pub spacing: Duration,
    /// Fallback cooldown for a rate-limit response without timing metadata.
    pub cooldown: Duration,
    /// Remaining quota that must be retained for non-refresh traffic.
    pub reserve: i64,
}

/// Durable rate-limit state shared by every worker and ingest process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceRateState {
    /// Remaining upstream quota when the service reports it.
    pub remaining: Option<i64>,
    /// Unix second at which the reported quota resets.
    pub reset_at: i64,
    /// Unix second before which all requests must defer.
    pub cooldown_until: i64,
}

/// A successful or rate-limited upstream operation.
#[derive(Debug)]
pub(crate) enum UpstreamOutcome<T> {
    /// The operation can continue.
    Ready(T),
    /// The operation should be retried after this delay.
    Deferred(Duration),
}

impl<T> UpstreamOutcome<T> {
    /// Converts a deferred result into a clear one-shot error.
    pub(crate) fn into_result(self, service: UpstreamService) -> Result<T, ohno::AppError> {
        match self {
            Self::Ready(value) => Ok(value),
            Self::Deferred(delay) => Err(ohno::app_err!(
                "{service} upstream is rate limited; retry after {} seconds",
                delay.as_secs().max(1)
            )),
        }
    }
}

#[derive(Debug)]
struct RuntimeState {
    next_start: std::time::Instant,
    cooldown_until: std::time::Instant,
}

#[derive(Debug)]
struct ServiceRuntime {
    semaphore: Arc<Semaphore>,
    state: Mutex<RuntimeState>,
}

/// Shares upstream concurrency, spacing, and cooldown state across callers.
#[derive(Clone, Debug)]
pub(crate) struct UpstreamRateController {
    http: HttpClient,
    clock: Clock,
    store: Option<FactStore>,
    services: Arc<[ServiceRuntime; 7]>,
}

impl UpstreamRateController {
    /// Creates a controller without durable shared state.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_clock_and_store(Clock::new_tokio(), None)
    }

    /// Creates a controller that persists rate state in the supplied store.
    #[must_use]
    pub(crate) fn with_store(store: FactStore) -> Self {
        Self::with_clock_and_store(Clock::new_tokio(), Some(store))
    }

    #[must_use]
    fn with_clock_and_store(clock: Clock, store: Option<FactStore>) -> Self {
        let now = clock.instant();
        let services = Arc::new(ALL_SERVICES.map(|service| ServiceRuntime {
            semaphore: Arc::new(Semaphore::new(service.policy().concurrency)),
            state: Mutex::new(RuntimeState {
                next_start: now,
                cooldown_until: now,
            }),
        }));
        Self {
            http: crate::http::client_without_retries(),
            clock,
            store,
            services,
        }
    }

    /// Acquires one concurrency slot after persisted and local cooldown checks.
    pub(crate) async fn acquire(
        &self,
        service: UpstreamService,
        traffic_class: TrafficClass,
    ) -> Result<UpstreamOutcome<UpstreamPermit>, ohno::AppError> {
        let runtime = &self.services[service_index(service)];
        let permit = Arc::clone(&runtime.semaphore)
            .acquire_owned()
            .await
            .map_err(|_error| ohno::app_err!("upstream {service} concurrency limiter closed"))?;

        let persisted_delay = self.persisted_cooldown(service, traffic_class).await?;
        if let Some(delay) = persisted_delay {
            return Ok(UpstreamOutcome::Deferred(delay));
        }

        let now = self.clock.instant();
        let local_cooldown = {
            let state = runtime.state.lock().await;
            state.cooldown_until.saturating_duration_since(now)
        };
        if !local_cooldown.is_zero() {
            return Ok(UpstreamOutcome::Deferred(local_cooldown));
        }
        let delay = {
            let mut state = runtime.state.lock().await;
            let scheduled = state.next_start.max(now);
            state.next_start = scheduled + service.policy().spacing;
            scheduled.saturating_duration_since(now)
        };
        if !delay.is_zero() {
            self.clock.delay(delay).await;
        }
        let persisted_delay = self.persisted_cooldown(service, traffic_class).await?;
        if let Some(delay) = persisted_delay {
            return Ok(UpstreamOutcome::Deferred(delay));
        }
        let now = self.clock.instant();
        let local_cooldown = {
            let state = runtime.state.lock().await;
            state.cooldown_until.saturating_duration_since(now)
        };
        if !local_cooldown.is_zero() {
            return Ok(UpstreamOutcome::Deferred(local_cooldown));
        }
        Ok(UpstreamOutcome::Ready(UpstreamPermit { permit }))
    }

    /// Sends one GET without transport retries and observes upstream rate-limit metadata.
    pub(crate) async fn get(
        &self,
        service: UpstreamService,
        traffic_class: TrafficClass,
        url: url::Url,
        headers: std::collections::BTreeMap<&'static str, String>,
        authorization: Option<fetch::HeaderValue>,
    ) -> Result<UpstreamOutcome<UpstreamHttpResponse>, ohno::AppError> {
        let stopwatch = self.clock.stopwatch();
        let acquired = self.acquire(service, traffic_class).await?;
        let permit = match acquired {
            UpstreamOutcome::Ready(permit) => permit,
            UpstreamOutcome::Deferred(delay) => {
                emit_upstream_rate_limited(&sink(), "upstream_request", service.as_str(), None, delay.as_secs().max(1), None);
                return Ok(UpstreamOutcome::Deferred(delay));
            }
        };
        let response = match crate::http::get(&self.http, url, headers, authorization).await {
            Ok(response) => response,
            Err(error) => {
                let message = error.to_string();
                let duration_ms = u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX);
                emit_upstream_request(&sink(), "upstream_request", service.as_str(), None, duration_ms, "failed", None);
                emit_operation(
                    &sink(),
                    Operation {
                        operation: "upstream_request",
                        duration_ms: Some(duration_ms),
                        outcome: "failed",
                        error_kind: Some("transport"),
                        error: Some(&message),
                        upstream_service: Some(service.as_str()),
                        ..Operation::default()
                    },
                    true,
                );
                return Err(error);
            }
        };
        let observation = RateObservation::from_headers(response.status(), response.headers(), unix_seconds(&self.clock)?);
        let duration_ms = u64::try_from(stopwatch.elapsed().as_millis()).unwrap_or(u64::MAX);
        let delay = observation.deferred_delay(service.policy());
        emit_upstream_request(
            &sink(),
            "upstream_request",
            service.as_str(),
            Some(response.status().as_u16()),
            duration_ms,
            if delay.is_some() { "rate_limited" } else { "completed" },
            observation.remaining,
        );
        self.persist_observation(service, observation).await?;
        if let Some(delay) = delay {
            self.extend_local_cooldown(service, delay).await;
            emit_upstream_rate_limited(
                &sink(),
                "upstream_request",
                service.as_str(),
                Some(response.status().as_u16()),
                delay.as_secs().max(1),
                observation.remaining,
            );
            return Ok(UpstreamOutcome::Deferred(delay));
        }
        Ok(UpstreamOutcome::Ready(UpstreamHttpResponse { response, permit }))
    }

    pub(crate) async fn record_error_cooldown(&self, service: UpstreamService, delay: Duration) -> Result<(), ohno::AppError> {
        let now = unix_seconds(&self.clock)?;
        let cooldown_until = now.saturating_add(i64::try_from(delay.as_secs()).unwrap_or(i64::MAX));
        if let Some(store) = &self.store {
            let previous = store.read_service_rate_state(service.as_str()).await?;
            store
                .update_service_rate_state(
                    service.as_str(),
                    ServiceRateState {
                        remaining: previous.and_then(|state| state.remaining),
                        reset_at: previous.map_or(0, |state| state.reset_at),
                        cooldown_until,
                    },
                )
                .await?;
        }
        self.extend_local_cooldown(service, delay).await;
        Ok(())
    }

    async fn persisted_cooldown(&self, service: UpstreamService, traffic_class: TrafficClass) -> Result<Option<Duration>, ohno::AppError> {
        let now = unix_seconds(&self.clock)?;
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let Some(state) = store.read_service_rate_state(service.as_str()).await? else {
            return Ok(None);
        };
        Ok(state.deferred_delay(service.policy(), traffic_class, now))
    }

    async fn persist_observation(&self, service: UpstreamService, observation: RateObservation) -> Result<(), ohno::AppError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let now = unix_seconds(&self.clock)?;
        let policy = service.policy();
        let delay = observation.deferred_delay(policy);
        let exhausted = observation.remaining.is_some_and(|remaining| remaining == 0);
        let missing_reset = exhausted && observation.reset_at.is_none();
        if delay.is_none() && observation.remaining.is_none() && observation.reset_at.is_none() {
            return Ok(());
        }
        let previous = store.read_service_rate_state(service.as_str()).await?;
        let cooldown_until = delay.map(|delay| now.saturating_add(i64::try_from(delay.as_secs()).unwrap_or(i64::MAX)));
        let cooldown_until = cooldown_until
            .or_else(|| missing_reset.then(|| now.saturating_add(i64::try_from(policy.cooldown.as_secs()).unwrap_or(i64::MAX))))
            .or_else(|| previous.as_ref().map(|state| state.cooldown_until))
            .unwrap_or(0);
        let state = ServiceRateState {
            remaining: observation
                .remaining
                .or_else(|| previous.as_ref().and_then(|state| state.remaining)),
            reset_at: observation
                .reset_at
                .or_else(|| previous.as_ref().map(|state| state.reset_at))
                .unwrap_or(0),
            cooldown_until,
        };
        store.update_service_rate_state(service.as_str(), state).await
    }

    async fn extend_local_cooldown(&self, service: UpstreamService, delay: Duration) {
        let until = self.clock.instant() + delay;
        let runtime = &self.services[service_index(service)];
        let mut state = runtime.state.lock().await;
        state.cooldown_until = state.cooldown_until.max(until);
        state.next_start = state.next_start.max(until);
    }
}

/// A permit covering one in-flight upstream operation.
#[derive(Debug)]
pub(crate) struct UpstreamPermit {
    #[expect(dead_code, reason = "the permit field intentionally retains concurrency ownership by RAII")]
    permit: OwnedSemaphorePermit,
}

/// One HTTP response that retains its concurrency permit through body consumption.
#[derive(Debug)]
pub(crate) struct UpstreamHttpResponse {
    response: HttpResponse,
    permit: UpstreamPermit,
}

impl UpstreamHttpResponse {
    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(crate) fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    pub(crate) fn into_parts(self) -> (HttpResponse, UpstreamPermit) {
        (self.response, self.permit)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RateObservation {
    status: Option<StatusCode>,
    remaining: Option<i64>,
    reset_at: Option<i64>,
    retry_after: Option<Duration>,
    now_secs: i64,
}

impl RateObservation {
    fn from_headers(status: StatusCode, headers: &HeaderMap, now_secs: i64) -> Self {
        Self {
            status: Some(status),
            remaining: header_i64(headers, "x-ratelimit-remaining").or_else(|| header_i64(headers, "ratelimit-remaining")),
            reset_at: header_i64(headers, "x-ratelimit-reset")
                .or_else(|| header_i64(headers, "ratelimit-reset").map(|delay_secs| now_secs.saturating_add(delay_secs.max(0)))),
            retry_after: headers
                .get("retry-after")
                .and_then(|header| header.to_str().ok())
                .and_then(|value| parse_retry_after(value, now_secs)),
            now_secs,
        }
    }

    fn deferred_delay(self, policy: ServicePolicy) -> Option<Duration> {
        let status = self.status?;
        let rate_limited = status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN && (self.remaining == Some(0) || self.retry_after.is_some()))
            || (status == StatusCode::SERVICE_UNAVAILABLE && self.retry_after.is_some());
        if !rate_limited {
            return None;
        }
        let reset_delay = self
            .reset_at
            .map(|reset_at| Duration::from_secs(reset_at.saturating_sub(self.now_secs).max(0).cast_unsigned()));
        Some(
            self.retry_after
                .into_iter()
                .chain(reset_delay)
                .max()
                .filter(|delay| !delay.is_zero())
                .unwrap_or_else(|| policy.cooldown.max(DEFAULT_COOLDOWN)),
        )
    }
}

impl ServiceRateState {
    fn deferred_delay(self, policy: ServicePolicy, traffic_class: TrafficClass, now_secs: i64) -> Option<Duration> {
        let cooldown = (self.cooldown_until > now_secs).then(|| self.cooldown_until.saturating_sub(now_secs).cast_unsigned());
        let quota_exhausted = self.remaining.is_some_and(|remaining| remaining == 0);
        let reset = (quota_exhausted && self.reset_at > now_secs).then(|| self.reset_at.saturating_sub(now_secs).cast_unsigned());
        let reserve = (traffic_class == TrafficClass::Refresh
            && policy.reserve > 0
            && self.remaining.is_some_and(|remaining| remaining <= policy.reserve)
            && self.reset_at > now_secs)
            .then(|| self.reset_at.saturating_sub(now_secs).cast_unsigned());
        cooldown
            .into_iter()
            .chain(reset)
            .chain(reserve)
            .max()
            .filter(|delay| *delay > 0)
            .map(Duration::from_secs)
    }
}

fn service_index(service: UpstreamService) -> usize {
    match service {
        UpstreamService::Github => 0,
        UpstreamService::Codeberg => 1,
        UpstreamService::Codecov => 2,
        UpstreamService::DocsRs => 3,
        UpstreamService::CratesIo => 4,
        UpstreamService::Rustsec => 5,
        UpstreamService::Git => 6,
    }
}

fn header_i64(headers: &HeaderMap, name: &'static str) -> Option<i64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn parse_retry_after(value: &str, now_secs: i64) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(value).ok()?;
    Some(Duration::from_secs(
        retry_at.as_second().saturating_sub(now_secs).max(0).cast_unsigned(),
    ))
}

fn unix_seconds(clock: &Clock) -> Result<i64, ohno::AppError> {
    let duration = clock
        .system_time()
        .duration_since(UNIX_EPOCH)
        .map_err(|_error| ohno::app_err!("controlled upstream clock predates Unix epoch"))?;
    i64::try_from(duration.as_secs()).map_err(|_error| ohno::app_err!("upstream clock exceeds supported Unix timestamp range"))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use fetch::StatusCode;
    use tick::ClockControl;

    use super::{DEFAULT_COOLDOWN, RateObservation, ServicePolicy, ServiceRateState, TrafficClass, UpstreamService, parse_retry_after};

    #[test]
    fn service_names_and_policies_are_exact() {
        let expected = [
            ("github", 2, 250, 100),
            ("codeberg", 2, 500, 20),
            ("codecov", 2, 500, 10),
            ("docs_rs", 2, 500, 0),
            ("crates_io", 4, 200, 0),
            ("rustsec", 1, 1_000, 0),
            ("git", 2, 500, 0),
        ];
        for (service, (name, concurrency, spacing_ms, reserve)) in super::ALL_SERVICES.into_iter().zip(expected) {
            assert_eq!(service.as_str(), name);
            let policy = service.policy();
            assert_eq!(policy.concurrency, concurrency);
            assert_eq!(policy.spacing, Duration::from_millis(spacing_ms));
            assert_eq!(policy.cooldown, Duration::from_secs(60));
            assert_eq!(policy.reserve, reserve);
        }
    }

    #[test]
    fn classifies_uniform_rate_limit_responses() {
        let policy = UpstreamService::Github.policy();
        assert_eq!(
            RateObservation {
                status: Some(StatusCode::TOO_MANY_REQUESTS),
                ..Default::default()
            }
            .deferred_delay(policy),
            Some(DEFAULT_COOLDOWN)
        );
        assert_eq!(
            RateObservation {
                status: Some(StatusCode::FORBIDDEN),
                remaining: Some(0),
                reset_at: Some(25),
                now_secs: 10,
                ..Default::default()
            }
            .deferred_delay(policy),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            RateObservation {
                status: Some(StatusCode::SERVICE_UNAVAILABLE),
                retry_after: Some(Duration::from_secs(8)),
                ..Default::default()
            }
            .deferred_delay(policy),
            Some(Duration::from_secs(8))
        );
        assert_eq!(
            RateObservation {
                status: Some(StatusCode::SERVICE_UNAVAILABLE),
                ..Default::default()
            }
            .deferred_delay(policy),
            None
        );
        assert_eq!(
            RateObservation {
                status: Some(StatusCode::FORBIDDEN),
                remaining: Some(50),
                reset_at: Some(2_000),
                now_secs: 1_000,
                ..Default::default()
            }
            .deferred_delay(policy),
            None
        );
    }

    #[test]
    fn persisted_state_preserves_reserve_and_cooldown() {
        let policy = ServicePolicy {
            reserve: 100,
            ..UpstreamService::Github.policy()
        };
        assert_eq!(
            ServiceRateState {
                remaining: Some(0),
                reset_at: 1_020,
                cooldown_until: 0,
            }
            .deferred_delay(policy, TrafficClass::OnDemand, 1_000),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            ServiceRateState {
                remaining: Some(100),
                reset_at: 1_020,
                cooldown_until: 0,
            }
            .deferred_delay(policy, TrafficClass::OnDemand, 1_000),
            None
        );
        assert_eq!(
            ServiceRateState {
                remaining: None,
                reset_at: 0,
                cooldown_until: 1_030,
            }
            .deferred_delay(policy, TrafficClass::OnDemand, 1_000),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            ServiceRateState {
                remaining: Some(0),
                reset_at: 999,
                cooldown_until: 0,
            }
            .deferred_delay(policy, TrafficClass::OnDemand, 1_000),
            None
        );
        assert_eq!(
            ServiceRateState {
                remaining: Some(0),
                reset_at: 0,
                cooldown_until: 0,
            }
            .deferred_delay(policy, TrafficClass::OnDemand, 1_000),
            None
        );
    }

    #[test]
    fn refresh_reserve_includes_the_reserve_boundary() {
        let state = ServiceRateState {
            remaining: Some(100),
            reset_at: 1_020,
            cooldown_until: 0,
        };
        assert_eq!(
            state.deferred_delay(UpstreamService::Github.policy(), TrafficClass::Refresh, 1_000),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            state.deferred_delay(UpstreamService::Github.policy(), TrafficClass::OnDemand, 1_000),
            None
        );
    }

    #[test]
    fn fallback_cooldown_expiry_allows_probe_without_reset_time() {
        assert_eq!(
            ServiceRateState {
                remaining: Some(0),
                reset_at: 0,
                cooldown_until: 1_000,
            }
            .deferred_delay(UpstreamService::Github.policy(), TrafficClass::OnDemand, 1_000),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn controlled_clock_drives_spacing_without_wall_clock_waiting() {
        let control = ClockControl::new_at(SystemTime::UNIX_EPOCH + Duration::from_secs(10));
        let clock = control.to_clock();
        let controller = super::UpstreamRateController::with_clock_and_store(clock, None);
        let now = controller.clock.instant();
        let super::UpstreamOutcome::Ready(first) = controller
            .acquire(UpstreamService::Github, TrafficClass::OnDemand)
            .await
            .expect("first request is admitted")
        else {
            panic!("first request is unexpectedly deferred");
        };
        drop(first);
        control.advance(Duration::from_millis(249));
        let mut second = std::pin::pin!(controller.acquire(UpstreamService::Github, TrafficClass::OnDemand));
        assert!(futures_util::poll!(&mut second).is_pending());
        control.advance(Duration::from_millis(1));
        let super::UpstreamOutcome::Ready(_second) = second.await.expect("second request is admitted") else {
            panic!("second request is unexpectedly deferred");
        };
        assert_eq!(
            controller.clock.instant().saturating_duration_since(now),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn parses_retry_after_seconds_and_dates() {
        assert_eq!(parse_retry_after("12", 1_000), Some(Duration::from_secs(12)));
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 1970 00:17:00 GMT", 1_000),
            Some(Duration::from_secs(20))
        );
    }
}
