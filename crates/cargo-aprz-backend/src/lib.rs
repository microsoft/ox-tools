// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Runtime entry points for the cargo-aprz backend roles.

mod api;
pub mod config;
mod http;
pub mod ingest;
mod rate_control;
pub mod storage;
mod telemetry;
pub mod workers;

pub use config::{Cli, Command};
pub use ingest::ingest_with_store;
pub use rate_control::{ServicePolicy, ServiceRateState, UpstreamService};
#[doc(hidden)]
pub use telemetry::capture_logs_with;
pub use telemetry::{flush as flush_telemetry, init as init_telemetry};

/// Installs role-aware telemetry using explicit process configuration.
pub fn init_role_telemetry(cli: &Cli) {
    telemetry::init_for_role(
        cli.command.service_name(),
        cli.environment.clone(),
        cli.otlp_logs_endpoint.as_ref().map(ToString::to_string),
    );
}

/// Dispatches one parsed backend role to its runtime scaffold.
///
/// # Errors
///
/// Returns an error when role startup or execution fails.
pub fn run(command: &Command) -> Result<(), ohno::AppError> {
    telemetry::init_for_role(
        command.service_name(),
        std::env::var("APRZ_ENVIRONMENT").unwrap_or_else(|_| "local".to_owned()),
        std::env::var("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").ok(),
    );
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = runtime.block_on(async {
        match command {
            Command::ServeApi(options) => api::run(options).await,
            Command::RunWorker(options) => workers::run(options).await,
            Command::RunIngest(options) => ingest::run(options).await,
            Command::RunRefreshSweep(options) => workers::refresh_sweep::run(options).await,
        }
    });
    if let Err(error) = telemetry::flush() {
        eprintln!("backend telemetry flush failed: {error}");
    }
    result
}

pub use api::{CatalogReload, api_router, api_router_with_afd_id, api_router_with_clock, api_router_with_reload};
pub use workers::refresh_sweep::run_with_store as run_refresh_sweep;
