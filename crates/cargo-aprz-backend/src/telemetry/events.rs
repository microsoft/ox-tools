// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Typed, zero-PII backend telemetry events and scoped enrichments.

use observed::{Enrichment, emit, event};

/// Stable operational context attached to every event emitted while one request is active.
#[derive(Clone, Debug, Enrichment)]
pub(crate) struct CorrelationContext {
    /// Correlation identifier generated at the public edge or queue boundary.
    #[dimension(log = "correlation_id")]
    #[unredacted]
    pub(crate) correlation_id: String,
}

/// Stable operational context for one queued worker operation.
#[derive(Clone, Debug, Enrichment)]
pub(crate) struct JobContext {
    /// Queue carrying the operation.
    #[dimension(log = "queue")]
    #[unredacted]
    pub(crate) queue: String,
    /// Queue-provided message identifier.
    #[dimension(log = "queue_message_id")]
    #[unredacted]
    pub(crate) queue_message_id: String,
    /// Queue dequeue attempt.
    #[dimension(log = "attempt")]
    #[unredacted]
    pub(crate) attempt: u64,
    /// Worker artifact kind.
    #[dimension(log = "job_kind")]
    #[unredacted]
    pub(crate) job_kind: String,
    /// Canonical worker target.
    #[dimension(log = "target_key")]
    #[unredacted]
    pub(crate) target_key: String,
    /// Published package name when the target is package-scoped.
    #[dimension(log = "package_name")]
    #[unredacted]
    #[if_none(drop)]
    pub(crate) package_name: Option<String>,
    /// Published package version when the target is package-scoped.
    #[dimension(log = "package_version")]
    #[unredacted]
    #[if_none(drop)]
    pub(crate) package_version: Option<String>,
    /// Canonical repository specification when the target is repository-scoped.
    #[dimension(log = "repo_spec")]
    #[unredacted]
    #[if_none(drop)]
    pub(crate) repo_spec: Option<String>,
}

/// Values supplied to one ordinary backend operation event.
#[derive(Clone, Copy, Debug, Default)]
#[expect(
    clippy::struct_field_names,
    reason = "the standardized telemetry schema requires the `operation` field name"
)]
pub(crate) struct Operation<'a> {
    pub(crate) operation: &'a str,
    pub(crate) http_status: Option<u16>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) outcome: &'a str,
    pub(crate) error_kind: Option<&'a str>,
    pub(crate) error: Option<&'a str>,
    pub(crate) retry_after_secs: Option<u64>,
    pub(crate) rate_limit_remaining: Option<i64>,
    pub(crate) upstream_service: Option<&'a str>,
}

#[event("aprz.api.request")]
#[info("api request")]
struct ApiRequestEvent<'a> {
    #[dimension(log = "path")]
    #[unredacted]
    path: &'a str,
    #[dimension(log = "http_status")]
    #[unredacted]
    http_status: u16,
    #[dimension(log = "artifact_status")]
    #[unredacted]
    artifact_status: &'a str,
    #[dimension(log = "duration_ms")]
    #[unredacted]
    duration_ms: u64,
    #[dimension(log = "operation")]
    #[unredacted]
    operation: &'a str,
    #[dimension(log = "outcome")]
    #[unredacted]
    outcome: &'a str,
}

#[event("aprz.operation")]
#[info("APrz operation {outcome}")]
struct OperationEvent<'a> {
    #[dimension(log = "operation")]
    #[unredacted]
    operation: &'a str,
    #[dimension(log = "http_status")]
    #[unredacted]
    #[if_none(drop)]
    http_status: Option<u16>,
    #[dimension(log = "duration_ms")]
    #[unredacted]
    #[if_none(drop)]
    duration_ms: Option<u64>,
    #[dimension(log = "outcome")]
    #[unredacted]
    outcome: &'a str,
    #[dimension(log = "error_kind")]
    #[unredacted]
    #[if_none(drop)]
    error_kind: Option<&'a str>,
    #[dimension(log = "error")]
    #[unredacted]
    #[if_none(drop)]
    error: Option<&'a str>,
    #[dimension(log = "retry_after_secs")]
    #[unredacted]
    #[if_none(drop)]
    retry_after_secs: Option<u64>,
    #[dimension(log = "rate_limit_remaining")]
    #[unredacted]
    #[if_none(drop)]
    rate_limit_remaining: Option<i64>,
    #[dimension(log = "upstream_service")]
    #[unredacted]
    #[if_none(drop)]
    upstream_service: Option<&'a str>,
}

#[event("aprz.operation.failure")]
#[warning("APrz operation {outcome}")]
struct OperationFailureEvent<'a> {
    #[dimension(log = "operation")]
    #[unredacted]
    operation: &'a str,
    #[dimension(log = "http_status")]
    #[unredacted]
    #[if_none(drop)]
    http_status: Option<u16>,
    #[dimension(log = "duration_ms")]
    #[unredacted]
    #[if_none(drop)]
    duration_ms: Option<u64>,
    #[dimension(log = "outcome")]
    #[unredacted]
    outcome: &'a str,
    #[dimension(log = "error_kind")]
    #[unredacted]
    #[if_none(drop)]
    error_kind: Option<&'a str>,
    #[dimension(log = "error")]
    #[unredacted]
    #[if_none(drop)]
    error: Option<&'a str>,
    #[dimension(log = "retry_after_secs")]
    #[unredacted]
    #[if_none(drop)]
    retry_after_secs: Option<u64>,
    #[dimension(log = "rate_limit_remaining")]
    #[unredacted]
    #[if_none(drop)]
    rate_limit_remaining: Option<i64>,
    #[dimension(log = "upstream_service")]
    #[unredacted]
    #[if_none(drop)]
    upstream_service: Option<&'a str>,
}

#[event("aprz.upstream.request")]
#[info("Upstream {operation} {outcome}")]
struct UpstreamRequestEvent<'a> {
    #[dimension(log = "operation")]
    #[unredacted]
    operation: &'a str,
    #[dimension(log = "upstream_service")]
    #[unredacted]
    upstream_service: &'a str,
    #[dimension(log = "http_status")]
    #[unredacted]
    #[if_none(drop)]
    http_status: Option<u16>,
    #[dimension(log = "duration_ms")]
    #[unredacted]
    duration_ms: u64,
    #[dimension(log = "outcome")]
    #[unredacted]
    outcome: &'a str,
    #[dimension(log = "rate_limit_remaining")]
    #[unredacted]
    #[if_none(drop)]
    rate_limit_remaining: Option<i64>,
}

#[event("aprz.upstream.rate_limited")]
#[warning("Upstream {upstream_service} rate limited")]
struct UpstreamRateLimitedEvent<'a> {
    #[dimension(log = "operation")]
    #[unredacted]
    operation: &'a str,
    #[dimension(log = "upstream_service")]
    #[unredacted]
    upstream_service: &'a str,
    #[dimension(log = "http_status")]
    #[unredacted]
    #[if_none(drop)]
    http_status: Option<u16>,
    #[dimension(log = "retry_after_secs")]
    #[unredacted]
    retry_after_secs: u64,
    #[dimension(log = "rate_limit_remaining")]
    #[unredacted]
    #[if_none(drop)]
    rate_limit_remaining: Option<i64>,
    #[dimension(log = "outcome")]
    #[unredacted]
    outcome: &'a str,
}

/// Emits one ordinary or failed operation event using the standardized backend field set.
pub(crate) fn emit_operation(sink: &observed::Sink, operation: Operation<'_>, failed: bool) {
    if failed {
        emit!(
            sink,
            OperationFailureEvent {
                operation: operation.operation,
                http_status: operation.http_status,
                duration_ms: operation.duration_ms,
                outcome: operation.outcome,
                error_kind: operation.error_kind,
                error: operation.error,
                retry_after_secs: operation.retry_after_secs,
                rate_limit_remaining: operation.rate_limit_remaining,
                upstream_service: operation.upstream_service,
            }
        );
    } else {
        emit!(
            sink,
            OperationEvent {
                operation: operation.operation,
                http_status: operation.http_status,
                duration_ms: operation.duration_ms,
                outcome: operation.outcome,
                error_kind: operation.error_kind,
                error: operation.error,
                retry_after_secs: operation.retry_after_secs,
                rate_limit_remaining: operation.rate_limit_remaining,
                upstream_service: operation.upstream_service,
            }
        );
    }
}

/// Emits the completed public API request record.
pub(crate) fn emit_api_request(
    sink: &observed::Sink,
    path: &str,
    http_status: u16,
    artifact_status: &str,
    duration_ms: u64,
    outcome: &str,
) {
    emit!(
        sink,
        ApiRequestEvent {
            path,
            http_status,
            artifact_status,
            duration_ms,
            operation: "api_request",
            outcome,
        }
    );
}

/// Emits a completed upstream request with rate-limit metadata.
pub(crate) fn emit_upstream_request(
    sink: &observed::Sink,
    operation: &str,
    upstream_service: &str,
    http_status: Option<u16>,
    duration_ms: u64,
    outcome: &str,
    rate_limit_remaining: Option<i64>,
) {
    emit!(
        sink,
        UpstreamRequestEvent {
            operation,
            upstream_service,
            http_status,
            duration_ms,
            outcome,
            rate_limit_remaining,
        }
    );
}

/// Emits a provider rate-limit decision that queue consumers must defer.
pub(crate) fn emit_upstream_rate_limited(
    sink: &observed::Sink,
    operation: &str,
    upstream_service: &str,
    http_status: Option<u16>,
    retry_after_secs: u64,
    rate_limit_remaining: Option<i64>,
) {
    emit!(
        sink,
        UpstreamRateLimitedEvent {
            operation,
            upstream_service,
            http_status,
            retry_after_secs,
            rate_limit_remaining,
            outcome: "deferred",
        }
    );
}
