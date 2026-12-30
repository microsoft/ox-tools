// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use ohno::app_err;
use url::Url;

use crate::config::StorageOptions;

/// Validated endpoints for the independent Azure Storage services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageEndpoints {
    account: String,
    blob: Url,
    table: Url,
    queue: Url,
}

impl StorageEndpoints {
    /// Creates the public Azure endpoints for an account.
    pub fn azure(account: impl Into<String>) -> Result<Self, ohno::AppError> {
        let account = account.into();
        Ok(Self {
            blob: Url::parse(&format!("https://{account}.blob.core.windows.net"))?,
            table: Url::parse(&format!("https://{account}.table.core.windows.net"))?,
            queue: Url::parse(&format!("https://{account}.queue.core.windows.net"))?,
            account,
        })
    }

    /// Creates service endpoints from command-line storage configuration.
    pub fn from_options(options: &StorageOptions) -> Result<Self, ohno::AppError> {
        if options.storage_endpoint.is_none()
            && options.storage_blob_endpoint.is_none()
            && options.storage_table_endpoint.is_none()
            && options.storage_queue_endpoint.is_none()
        {
            return Self::azure(&options.storage_account);
        }

        let fallback = options.storage_endpoint.as_ref();
        let blob = options
            .storage_blob_endpoint
            .as_ref()
            .or(fallback)
            .cloned()
            .ok_or_else(|| app_err!("Blob endpoint is required when custom storage endpoints are configured"))?;
        let table = options
            .storage_table_endpoint
            .as_ref()
            .or(fallback)
            .cloned()
            .ok_or_else(|| app_err!("Table endpoint is required when custom storage endpoints are configured"))?;
        let queue = options
            .storage_queue_endpoint
            .as_ref()
            .or(fallback)
            .cloned()
            .ok_or_else(|| app_err!("Queue endpoint is required when custom storage endpoints are configured"))?;

        Ok(Self::custom(options.storage_account.clone(), blob, table, queue))
    }

    /// Creates endpoints for Azurite or another compatible service.
    #[must_use]
    pub fn custom(account: impl Into<String>, blob: Url, table: Url, queue: Url) -> Self {
        Self {
            account: account.into(),
            blob,
            table,
            queue,
        }
    }

    /// Creates one Azurite host with conventional account paths.
    pub fn azurite(account: impl Into<String>, blob_port: u16, table_port: u16, queue_port: u16) -> Result<Self, ohno::AppError> {
        let account = account.into();
        let blob = Url::parse(&format!("http://127.0.0.1:{blob_port}/{account}"))?;
        let table = Url::parse(&format!("http://127.0.0.1:{table_port}/{account}"))?;
        let queue = Url::parse(&format!("http://127.0.0.1:{queue_port}/{account}"))?;
        Ok(Self::custom(account, blob, table, queue))
    }

    /// Builds a Blob service URL.
    #[must_use]
    pub fn blob(&self, path: &str) -> Url {
        join(&self.blob, path)
    }

    /// Builds a Table service URL.
    #[must_use]
    pub fn table(&self, path: &str) -> Url {
        join(&self.table, path)
    }

    /// Builds a Queue service URL.
    #[must_use]
    pub fn queue(&self, path: &str) -> Url {
        join(&self.queue, path)
    }

    /// Returns the account used for `SharedKey` canonicalization.
    #[must_use]
    pub fn account(&self) -> &str {
        &self.account
    }
}

fn join(endpoint: &Url, path: &str) -> Url {
    let mut endpoint = endpoint.clone();
    let base = endpoint.path().trim_end_matches('/');
    endpoint.set_path(&format!("{base}/{}", path.trim_start_matches('/')));
    endpoint
}
