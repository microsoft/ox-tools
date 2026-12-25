// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Focused fact providers used by queue workers.

pub mod code;
pub mod coverage;
pub mod docs;
pub mod git;
pub mod hosting;
mod process;

use core::fmt::Debug;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use cargo_aprz_protocol::RepoSpec;
use fetch::http::header::ACCEPT;
use fetch::{HttpClient, HttpResponse, StatusCode};
use futures_util::StreamExt;
use http_body_util::BodyExt as _;
use ohno::{IntoAppError, app_err};
use tokio::sync::Mutex;
use tokio::time::Instant;
use url::Url;

use crate::config::WorkerOptions;

/// Resolves canonical repository identities into clone transport URLs.
pub trait RepoCloneUrlResolver: Debug + Send + Sync {
    /// Returns the clone URL for one canonical repository.
    ///
    /// # Errors
    ///
    /// Returns an error when the resolver cannot produce a clone URL.
    fn resolve(&self, repo: &RepoSpec) -> Result<Url, ohno::AppError>;
}

/// Resolves repositories through their canonical HTTPS URLs.
#[derive(Debug, Default, Clone, Copy)]
pub struct CanonicalRepoCloneUrlResolver;

impl RepoCloneUrlResolver for CanonicalRepoCloneUrlResolver {
    fn resolve(&self, repo: &RepoSpec) -> Result<Url, ohno::AppError> {
        let mut url = repo.url().clone();
        url.path_segments_mut()
            .map_err(|()| app_err!("canonical repository URL is not hierarchical"))?
            .pop_if_empty();
        Ok(url)
    }
}

/// Resolves every repository to one test or mirror URL.
#[derive(Debug, Clone)]
pub struct FixedRepoCloneUrlResolver {
    url: Url,
}

impl FixedRepoCloneUrlResolver {
    /// Creates a resolver that always clones the supplied URL.
    #[must_use]
    pub const fn new(url: Url) -> Self {
        Self { url }
    }
}

impl RepoCloneUrlResolver for FixedRepoCloneUrlResolver {
    fn resolve(&self, _repo: &RepoSpec) -> Result<Url, ohno::AppError> {
        Ok(self.url.clone())
    }
}

/// Shared endpoint and clone-URL configuration for all focused providers.
#[derive(Clone, Debug)]
pub struct ProviderConfig {
    /// Base URL for crates.io-compatible crate downloads.
    pub crates_download_base_url: Url,
    /// Base URL for docs.rs-compatible rustdoc JSON.
    pub docs_rs_base_url: Url,
    /// Base URL for GitHub-compatible repository APIs.
    pub github_base_url: Url,
    /// Base URL for Codeberg-compatible repository APIs.
    pub codeberg_base_url: Url,
    /// Base URL for Codecov-compatible coverage APIs.
    pub codecov_base_url: Url,
    /// Canonical repository to clone transport mapping.
    pub repo_clone_url_resolver: Arc<dyn RepoCloneUrlResolver>,
}

impl ProviderConfig {
    /// Builds provider endpoints from validated worker command-line settings.
    #[must_use]
    pub fn from_worker_options(options: &WorkerOptions) -> Self {
        Self {
            crates_download_base_url: options.crates_download_base_url.clone(),
            docs_rs_base_url: options.docs_rs_base_url.clone(),
            github_base_url: options.github_base_url.clone(),
            codeberg_base_url: options.codeberg_base_url.clone(),
            codecov_base_url: options.codecov_base_url.clone(),
            repo_clone_url_resolver: Arc::new(CanonicalRepoCloneUrlResolver),
        }
    }
}

/// Shared transport initialized once by a worker dispatcher.
#[derive(Clone, Debug)]
pub struct ProviderClient {
    http: HttpClient,
    github_http: HttpClient,
    github_next_allowed: Arc<Mutex<Instant>>,
}

impl Default for ProviderClient {
    fn default() -> Self {
        Self {
            http: crate::http::client(),
            github_http: crate::http::client_without_retries(),
            github_next_allowed: Arc::new(Mutex::new(Instant::now())),
        }
    }
}

impl ProviderClient {
    /// Builds a direct provider transport.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the remaining delay before the next GitHub request may start.
    pub(crate) async fn github_backoff_remaining(&self) -> Option<Duration> {
        let now = Instant::now();
        let next_allowed = *self.github_next_allowed.lock().await;
        (next_allowed > now).then(|| next_allowed.saturating_duration_since(now))
    }

    /// Extends the client-local delay before the next GitHub request.
    pub(crate) async fn extend_github_backoff(&self, delay: Duration) {
        let mut next_allowed = self.github_next_allowed.lock().await;
        *next_allowed = (*next_allowed).max(Instant::now() + delay);
    }

    async fn get(&self, url: Url, accept: &'static str) -> Result<HttpResponse, ohno::AppError> {
        crate::http::get(&self.http, url, BTreeMap::from([(ACCEPT.as_str(), accept.to_owned())]), None).await
    }

    async fn get_github(&self, url: Url) -> Result<HttpResponse, ohno::AppError> {
        crate::http::get(
            &self.github_http,
            url,
            BTreeMap::from([(ACCEPT.as_str(), "application/vnd.github+json, application/json".to_owned())]),
            None,
        )
        .await
    }
}

/// Reads one successful response body without exceeding a transfer cap.
pub(crate) async fn bounded_body(response: HttpResponse, limit: u64, operation: &'static str) -> Result<Bytes, ohno::AppError> {
    if response.status() != StatusCode::OK {
        return Err(app_err!("{operation} returned HTTP {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    let mut stream = std::pin::pin!(response.into_body().into_data_stream());
    while let Some(chunk) = stream.next().await {
        let mut chunk = chunk.into_app_err("reading external provider response")?;
        let bytes = chunk.copy_to_bytes(chunk.remaining());
        if bytes.len() as u64 > limit.saturating_sub(body.len() as u64) {
            return Err(app_err!("{operation} exceeded its transfer size limit"));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(Bytes::from(body))
}

/// Builds an endpoint URL from a base and relative path without guessing path separators.
pub(crate) fn endpoint(base: &Url, path: &str) -> Result<Url, ohno::AppError> {
    let mut url = base.clone();
    {
        let Some(mut segments) = url.path_segments_mut().ok() else {
            return Err(app_err!("provider base URL is not hierarchical"));
        };
        segments.pop_if_empty();
        for segment in path.split('/') {
            if !segment.is_empty() {
                segments.push(segment);
            }
        }
    }
    Ok(url)
}
