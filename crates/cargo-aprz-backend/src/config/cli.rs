// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZeroUsize;
use std::net::SocketAddr;

use clap::{Args, Parser, Subcommand, ValueEnum};
use url::Url;

/// Command-line selection and shared storage settings for every backend role.
#[derive(Debug, Clone, Parser)]
#[command(name = "cargo-aprz-backend")]
#[command(version, about)]
pub struct Cli {
    /// Deployment environment attached to every OpenTelemetry log resource.
    #[arg(long, env = "APRZ_ENVIRONMENT", default_value = "local", global = true, value_parser = parse_nonempty)]
    pub environment: String,

    /// OTLP/HTTP endpoint for native OpenTelemetry log export.
    #[arg(long, env = "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", global = true, value_parser = parse_http_url)]
    pub otlp_logs_endpoint: Option<Url>,

    #[command(subcommand)]
    pub command: Command,
}

/// Shared Azure Storage connection inputs accepted by each backend process.
#[derive(Debug, Clone, Args)]
#[expect(
    clippy::struct_field_names,
    reason = "the storage prefix produces unambiguous command-line option names after flattening"
)]
pub struct StorageOptions {
    /// Azure Storage account name.
    #[arg(long, value_parser = parse_nonempty)]
    pub storage_account: String,

    /// Blob, Table, and Queue container namespace.
    #[arg(long, default_value = "aprz", value_parser = parse_nonempty)]
    pub storage_container: String,

    /// Optional custom endpoint for Azurite or a compatible storage service.
    #[arg(long, value_parser = parse_storage_endpoint)]
    pub storage_endpoint: Option<Url>,

    /// Optional custom Blob service endpoint.
    #[arg(long, value_parser = parse_storage_endpoint)]
    pub storage_blob_endpoint: Option<Url>,

    /// Optional custom Table service endpoint.
    #[arg(long, value_parser = parse_storage_endpoint)]
    pub storage_table_endpoint: Option<Url>,

    /// Optional custom Queue service endpoint.
    #[arg(long, value_parser = parse_storage_endpoint)]
    pub storage_queue_endpoint: Option<Url>,

    /// Optional shared storage key for local Azurite development.
    #[arg(long, value_parser = parse_nonempty)]
    pub storage_key: Option<String>,
}

/// The independent runtime roles of the backend binary.
#[derive(Debug, Clone, Subcommand)]
#[expect(
    clippy::large_enum_variant,
    reason = "role options intentionally remain directly constructible through Clap without heap allocation"
)]
pub enum Command {
    ServeApi(ServeApiOptions),
    RunWorker(WorkerOptions),
    RunIngest(IngestOptions),
    RunRefreshSweep(RefreshSweepOptions),
}

impl Command {
    /// Returns the stable OpenTelemetry service name for this process role.
    #[must_use]
    pub const fn service_name(&self) -> &'static str {
        match self {
            Self::ServeApi(_) => "aprz-api",
            Self::RunWorker(_) => "aprz-worker",
            Self::RunIngest(_) => "aprz-ingest",
            Self::RunRefreshSweep(_) => "aprz-refresh",
        }
    }
}

/// Inputs for the public API Origin process.
#[derive(Debug, Clone, Args)]
pub struct ServeApiOptions {
    #[command(flatten)]
    pub storage: StorageOptions,

    /// TCP address on which the public API listens.
    #[arg(long, default_value = "0.0.0.0:8080")]
    pub listen: SocketAddr,

    /// Optional Azure Front Door ID required on non-probe requests.
    #[arg(long, env = "APRZ_AFD_ID")]
    pub afd_id: Option<String>,
}

/// Inputs for the queue worker process.
#[derive(Debug, Clone, Args)]
pub struct WorkerOptions {
    #[command(flatten)]
    pub storage: StorageOptions,

    /// Artifact classes handled by this worker; repeat to select multiple classes.
    #[arg(long = "worker-kind", value_enum)]
    pub worker_kinds: Vec<WorkerKind>,

    /// Maximum number of worker jobs executing concurrently.
    // A small default keeps local and constrained Azure jobs within bounded CPU and queue usage.
    #[arg(long, default_value = "4")]
    pub concurrency: NonZeroUsize,

    /// On-demand queue slots reserved from the worker concurrency limit.
    #[arg(long, default_value = "1")]
    pub ondemand_reserve: NonZeroUsize,

    /// GitHub API requests retained for interactive on-demand hosting jobs.
    #[arg(long, default_value = "100")]
    pub github_quota_reserve: i64,

    /// Published crate archive service.
    #[arg(long, default_value = "https://static.crates.io/crates", value_parser = parse_http_url)]
    pub crates_download_base_url: Url,

    /// docs.rs rustdoc JSON service.
    #[arg(long, default_value = "https://docs.rs", value_parser = parse_http_url)]
    pub docs_rs_base_url: Url,

    /// GitHub repository API service.
    #[arg(long, default_value = "https://api.github.com", value_parser = parse_http_url)]
    pub github_base_url: Url,

    /// Codeberg repository API service.
    #[arg(long, default_value = "https://codeberg.org/api/v1", value_parser = parse_http_url)]
    pub codeberg_base_url: Url,

    /// Codecov API service.
    #[arg(long, default_value = "https://api.codecov.io", value_parser = parse_http_url)]
    pub codecov_base_url: Url,
}

/// Worker jobs selected by the queue consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum WorkerKind {
    Code,
    Docs,
    Git,
    Hosting,
    Coverage,
}

/// Inputs for the daily Catalog ingestion process.
#[derive(Debug, Clone, Args)]
pub struct IngestOptions {
    #[command(flatten)]
    pub storage: StorageOptions,

    /// crates.io database dump archive.
    #[arg(long, default_value = "https://static.crates.io/db-dump.tar.gz", value_parser = parse_http_url)]
    pub crates_dump_url: Url,

    /// `RustSec` advisory database archive.
    #[arg(
        long,
        default_value = "https://github.com/rustsec/advisory-db/archive/refs/heads/main.tar.gz",
        value_parser = parse_http_url
    )]
    pub rustsec_archive_url: Url,

    /// Only ingest crate names beginning with this case-insensitive prefix.
    #[arg(long = "filter-crates", value_parser = parse_nonempty)]
    pub filter_crates: Vec<String>,
}

/// Inputs for the daily active-repository refresh scanner.
#[derive(Debug, Clone, Args)]
pub struct RefreshSweepOptions {
    #[command(flatten)]
    pub storage: StorageOptions,

    /// Maximum number of refresh jobs enqueued by one scan.
    // The daily sweep bounds a single run so one scan cannot monopolize the queue.
    #[arg(long, default_value = "10000")]
    pub max_jobs: NonZeroUsize,
}

fn parse_nonempty(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        Err("value must not be empty".to_string())
    } else {
        Ok(value.to_string())
    }
}

fn parse_storage_endpoint(value: &str) -> Result<Url, String> {
    let endpoint = Url::parse(value).map_err(|cause| format!("invalid storage endpoint: {cause}"))?;
    if !matches!(endpoint.scheme(), "http" | "https") || endpoint.host_str().is_none() {
        return Err("storage endpoint must be an HTTP(S) URL with a host".to_string());
    }
    Ok(endpoint)
}

fn parse_http_url(value: &str) -> Result<Url, String> {
    parse_storage_endpoint(value)
}
