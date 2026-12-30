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

use std::sync::Arc;

pub use auth::{EntraTokenProvider, StorageAuth, TokenProvider};
pub use blob::BlobClient;
pub use endpoints::StorageEndpoints;
pub use queue::{DequeuedMessage, QueueClient};
pub use store::{
    CatalogGenerationBlobs, CatalogGenerationFiles, CatalogManifest, ClaimOutcome, FactStore, JobMessage, PoisonMessageOutcome,
    StorageNames, TargetRefresh,
};
pub use table::{EntityInsert, EntityReplace, TableClient};

use crate::config::StorageOptions;

/// Creates a storage domain client from validated command-line configuration.
pub fn fact_store_from_options(options: &StorageOptions) -> Result<FactStore, ohno::AppError> {
    let endpoints = StorageEndpoints::from_options(options)?;
    let auth = match options.storage_key.as_deref() {
        Some(key) => StorageAuth::shared_key(&options.storage_account, key)?,
        None => StorageAuth::Bearer(Arc::new(EntraTokenProvider::new())),
    };
    Ok(FactStore::new(endpoints, auth, options.storage_container.clone()))
}
