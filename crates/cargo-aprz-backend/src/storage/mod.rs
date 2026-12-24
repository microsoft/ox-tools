// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Direct Azure Storage adapters and domain storage operations.

#![expect(
    clippy::missing_errors_doc,
    reason = "this private backend API reports operational transport and service failures through ohno::AppError"
)]

mod auth;
mod blob;
mod endpoints;
mod queue;
mod store;
mod table;
mod transport;

pub use auth::{EntraTokenProvider, StorageAuth, TokenProvider};
pub use blob::BlobClient;
pub use endpoints::StorageEndpoints;
pub use queue::{DequeuedMessage, QueueClient};
pub use store::{CatalogGenerationBlobs, CatalogManifest, ClaimOutcome, FactStore, JobMessage, PoisonMessageOutcome, TargetRefresh};
pub use table::{EntityInsert, EntityReplace, TableClient};

use crate::config::RefreshSweepOptions;

/// Retains validated refresh inputs at the role boundary for the later scanner.
pub(crate) fn run_refresh_sweep(_options: &RefreshSweepOptions) {}
