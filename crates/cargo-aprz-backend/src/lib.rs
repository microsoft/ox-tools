// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Runtime entry points for the cargo-aprz backend roles.

mod api;
pub mod config;
pub mod ingest;
pub mod storage;
mod telemetry;
mod workers;

pub use config::{Cli, Command};
pub use ingest::ingest_with_store;

/// Dispatches one parsed backend role to its runtime scaffold.
///
/// # Errors
///
/// Returns an error when role startup or execution fails.
pub fn run(command: &Command) -> Result<(), ohno::AppError> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async {
        match command {
            Command::ServeApi(options) => api::run(options).await,
            Command::RunWorker(options) => {
                workers::run(options);
                Ok(())
            }
            Command::RunIngest(options) => ingest::run(options).await,
            Command::RunRefreshSweep(options) => workers::refresh_sweep::run(options).await,
        }
    })
}

pub use api::{CatalogReload, api_router, api_router_with_clock, api_router_with_reload};
pub use workers::refresh_sweep::run_with_store as run_refresh_sweep;
