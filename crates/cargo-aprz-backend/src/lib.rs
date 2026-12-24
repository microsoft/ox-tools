// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Runtime entry points for the cargo-aprz backend roles.

mod api;
pub mod config;
mod ingest;
pub mod storage;
mod telemetry;
mod workers;

pub use config::{Cli, Command};

/// Dispatches one parsed backend role to its runtime scaffold.
pub fn run(command: &Command) {
    match command {
        Command::ServeApi(options) => api::run(options),
        Command::RunWorker(options) => workers::run(options),
        Command::RunIngest(options) => ingest::run(options),
        Command::RunRefreshSweep(options) => storage::run_refresh_sweep(options),
    }
}
