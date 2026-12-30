// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Native OpenTelemetry structured logging shared by every backend role.

mod events;

use std::sync::{Arc, Mutex, OnceLock, RwLock};

pub(crate) use events::{
    CorrelationContext, JobContext, Operation, emit_api_request, emit_operation, emit_upstream_rate_limited, emit_upstream_request,
};
use observed::Sink;
use observed_destination_core::{DestinationResult, LogDestination};
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogProcessor, LoggerProviderBuilder, SdkLogRecord};

/// Generates a UUID v4 correlation identifier at a request or queue boundary.
pub(crate) fn new_correlation_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

static SHARED_SINK: OnceLock<Sink> = OnceLock::new();
static CAPTURE_SINK: RwLock<Option<Sink>> = RwLock::new(None);
static CAPTURE_LOCK: Mutex<()> = Mutex::new(());

/// Installs stdout structured logging with process environment configuration.
pub fn init() {
    init_for_role(
        "aprz-api",
        std::env::var("APRZ_ENVIRONMENT").unwrap_or_else(|_| "local".to_owned()),
        std::env::var("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").ok(),
    );
}

/// Installs the role-specific structured log pipeline.
///
/// Invalid OTLP endpoints fall back to stdout logging rather than preventing the
/// service from starting.
pub(crate) fn init_for_role(service_name: &'static str, environment: impl Into<String>, endpoint: Option<String>) {
    let environment = environment.into();
    _ = SHARED_SINK.get_or_init(|| {
        build_sink(service_name, &environment, endpoint).unwrap_or_else(|error| {
            eprintln!("telemetry OTLP destination failed; stdout logging remains active: {error}");
            build_sink(service_name, "local", None).expect("stdout telemetry initialization cannot fail")
        })
    });
}

/// Returns the shared structured log sink, initializing a safe local fallback.
pub(crate) fn sink() -> Sink {
    if let Some(sink) = CAPTURE_SINK.read().expect("captured telemetry lock is not poisoned").as_ref() {
        return sink.clone();
    }
    SHARED_SINK
        .get_or_init(|| {
            let environment = std::env::var("APRZ_ENVIRONMENT").unwrap_or_else(|_| "local".to_owned());
            build_sink("aprz-api", &environment, std::env::var("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").ok())
                .expect("default telemetry initialization succeeds")
        })
        .clone()
}

/// Flushes all log destinations before process exit.
///
/// # Errors
///
/// Returns an error when one of the configured destinations cannot flush.
pub fn flush() -> Result<(), observed::SinkFlushError> {
    sink().flush()
}

/// Captures structured telemetry while one test-scope operation executes.
#[doc(hidden)]
pub fn capture_logs_with<F, R>(operation: F) -> (R, String)
where
    F: FnOnce() -> R,
{
    let _capture = CAPTURE_LOCK.lock().expect("captured telemetry lock is not poisoned");
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = observed_otel::builder()
        .resource(resource("aprz-api", "test"))
        .log(CapturedLogDestination(Arc::clone(&output)))
        .build()
        .expect("in-memory telemetry destination builds");
    *CAPTURE_SINK.write().expect("captured telemetry lock is not poisoned") = Some(sink.clone());
    let result = operation();
    sink.flush().expect("captured telemetry flushes");
    *CAPTURE_SINK.write().expect("captured telemetry lock is not poisoned") = None;

    (
        result,
        String::from_utf8(output.lock().expect("captured telemetry lock is not poisoned").clone())
            .expect("the structured telemetry formatter emits UTF-8"),
    )
}

#[derive(Clone, Debug)]
struct CapturedLogDestination(Arc<Mutex<Vec<u8>>>);

impl LogDestination for CapturedLogDestination {
    fn register(self, builder: LoggerProviderBuilder) -> DestinationResult<LoggerProviderBuilder> {
        Ok(builder.with_log_processor(CapturedLogProcessor(self.0)))
    }
}

#[derive(Debug)]
struct CapturedLogProcessor(Arc<Mutex<Vec<u8>>>);

impl LogProcessor for CapturedLogProcessor {
    fn emit(&self, data: &mut SdkLogRecord, instrumentation: &InstrumentationScope) {
        let mut output = self.0.lock().expect("captured telemetry lock is not poisoned");
        observed_destination_core::print_log_record(
            &mut *output,
            data,
            instrumentation,
            observed_destination_core::LogFormatConfig::default(),
        )
        .expect("captured telemetry formatting succeeds");
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _timeout: core::time::Duration) -> OTelSdkResult {
        Ok(())
    }

    fn set_resource(&mut self, _resource: &Resource) {}
}

fn build_sink(service_name: &'static str, environment: &str, endpoint: Option<String>) -> DestinationResult<Sink> {
    let mut builder = observed_otel::builder()
        .id(service_name)
        .resource(resource(service_name, environment))
        .log(observed_destination_stdout::stdout_logs());
    if let Some(endpoint) = endpoint.filter(|endpoint| !endpoint.trim().is_empty()) {
        builder = builder.log(OtlpLogDestination::new(endpoint));
    }
    builder.build()
}

fn resource(service_name: &str, environment: &str) -> Resource {
    Resource::builder_empty()
        .with_attributes([
            KeyValue::new("service.name", service_name.to_owned()),
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION").to_owned()),
            KeyValue::new("deployment.environment.name", environment.to_owned()),
        ])
        .build()
}

/// Native OTLP/HTTP log destination backed by the OpenTelemetry log exporter.
#[derive(Debug, Clone)]
pub(crate) struct OtlpLogDestination {
    endpoint: Arc<str>,
}

impl OtlpLogDestination {
    fn new(endpoint: String) -> Self {
        Self {
            endpoint: Arc::from(endpoint),
        }
    }
}

impl LogDestination for OtlpLogDestination {
    fn register(self, builder: LoggerProviderBuilder) -> DestinationResult<LoggerProviderBuilder> {
        let exporter = opentelemetry_otlp::LogExporter::builder()
            .with_http()
            .with_endpoint(self.endpoint.to_string())
            .build()?;
        Ok(builder.with_batch_exporter(exporter))
    }
}

#[cfg(test)]
mod tests {
    use observed::enrichment::EnrichFnExt;
    use opentelemetry::Key;
    use opentelemetry_sdk::logs::InMemoryLogExporter;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{CorrelationContext, JobContext, Operation, OtlpLogDestination, emit_operation, resource};

    #[tokio::test]
    async fn blocking_otlp_exporter_delivers_batch_on_sink_flush() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/logs"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let sink = observed_otel::builder()
            .resource(resource("aprz-test", "test"))
            .log(OtlpLogDestination::new(format!("{}/v1/logs", server.uri())))
            .build()
            .expect("OTLP telemetry destination builds");

        emit_operation(
            &sink,
            Operation {
                operation: "otlp_batch_test",
                outcome: "completed",
                ..Operation::default()
            },
            false,
        );
        sink.flush().expect("batch log export flushes");

        server.verify().await;
    }

    #[test]
    fn stdout_and_memory_capture_only_standardized_attributes() {
        let exporter = InMemoryLogExporter::default();
        let sink = observed_otel::builder()
            .resource(resource("aprz-worker", "test"))
            .log(observed_destination_memory::memory_logs(exporter.clone()))
            .build()
            .expect("memory telemetry builds");

        let secret = "person@example.test";
        (|| {
            emit_operation(
                &sink,
                Operation {
                    operation: "collect_coverage",
                    upstream_service: Some("codecov"),
                    http_status: Some(429),
                    duration_ms: Some(12),
                    outcome: "deferred",
                    error_kind: Some("rate_limit"),
                    error: Some("provider rejected request"),
                    retry_after_secs: Some(60),
                    rate_limit_remaining: Some(0),
                },
                true,
            );
        })
        .enrich(
            &sink,
            CorrelationContext {
                correlation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            },
        )
        .enrich(
            &sink,
            JobContext {
                queue: "jobs-ondemand".to_owned(),
                queue_message_id: "queue-message".to_owned(),
                attempt: 2,
                job_kind: "docs".to_owned(),
                target_key: "fixture@1.2.3".to_owned(),
                package_name: Some("fixture".to_owned()),
                package_version: Some("1.2.3".to_owned()),
                repo_spec: None,
            },
        )();
        sink.flush().expect("telemetry flushes");

        let logs = exporter.get_emitted_logs().expect("memory logs are readable");
        assert_eq!(logs.len(), 1);
        let mut rendered = Vec::new();
        observed_destination_core::print_log_record(
            &mut rendered,
            &logs[0].record,
            &logs[0].instrumentation,
            observed_destination_core::LogFormatConfig::default(),
        )
        .expect("memory telemetry formats");
        let rendered = String::from_utf8(rendered).expect("rendered telemetry is UTF-8");
        for expected in [
            "operation",
            "upstream_service",
            "http_status",
            "duration_ms",
            "outcome",
            "error_kind",
            "error",
            "retry_after_secs",
            "rate_limit_remaining",
            "correlation_id",
            "queue",
            "queue_message_id",
            "attempt",
            "job_kind",
            "target_key",
            "package_name",
            "package_version",
        ] {
            assert!(rendered.contains(expected), "{expected}: {rendered}");
        }
        assert!(!rendered.contains(secret), "{rendered}");
        assert_eq!(
            logs[0].resource.get(&Key::from_static_str("service.name")),
            Some("aprz-worker".into())
        );
        assert_eq!(
            logs[0].resource.get(&Key::from_static_str("deployment.environment.name")),
            Some("test".into())
        );
    }
}
