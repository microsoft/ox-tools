// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use fetch::http::header::{AUTHORIZATION, LOCATION, USER_AGENT};
use fetch::tokio::TokioDeps;
use fetch::{HeaderValue, HttpClient, HttpResponse, StatusCode};
use ohno::{IntoAppError, app_err};
use url::Url;

/// Maximum redirects accepted by external provider downloads.
const MAX_REDIRECTS: usize = 10;

/// Builds the shared direct HTTP transport for ingest and worker providers.
pub(crate) fn client() -> HttpClient {
    HttpClient::builder_tokio(TokioDeps::default())
        .tls_options(fetch::tls::TlsOptions::new_rustls())
        .insecure_allow_http()
        .build()
}

/// Builds a transport that exposes every response to the queue-visible caller.
pub(crate) fn client_without_retries() -> HttpClient {
    HttpClient::builder_tokio(TokioDeps::default())
        .tls_options(fetch::tls::TlsOptions::new_rustls())
        .insecure_allow_http()
        .standard_pipeline(|pipeline, _| pipeline.retry(|retry| retry.max_retry_attempts(0)))
        .build()
}

/// Sends one GET request while applying the backend redirect policy.
pub(crate) async fn get(
    client: &HttpClient,
    url: Url,
    headers: BTreeMap<&'static str, String>,
    authorization: Option<HeaderValue>,
) -> Result<HttpResponse, ohno::AppError> {
    let fallback = (url.host_str() == Some("static.crates.io")).then(|| {
        let mut fallback = url.clone();
        fallback
            .set_host(Some("fastly-static.crates.io"))
            .expect("the fixed ASCII fallback host is valid");
        fallback
    });
    match get_core(client, url, headers.clone(), authorization.clone()).await {
        Ok(response) => Ok(response),
        Err(error) => {
            if let Some(fallback) = fallback {
                // The CDN's canonical CNAME uses the same certificate and object namespace.
                get_core(client, fallback, headers, None).await
            } else {
                Err(error)
            }
        }
    }
}

async fn get_core(
    client: &HttpClient,
    url: Url,
    headers: BTreeMap<&'static str, String>,
    authorization: Option<HeaderValue>,
) -> Result<HttpResponse, ohno::AppError> {
    let initial_origin = url.origin();
    let mut current = validate_http_url(url)?;
    let mut authorization = authorization;

    for redirects in 0..=MAX_REDIRECTS {
        let mut request = client.get(current.as_str()).header(USER_AGENT, "cargo-aprz");
        for (name, value) in &headers {
            request = request.header(*name, value);
        }
        if let Some(value) = &authorization {
            request = request.header(AUTHORIZATION, value.clone());
        }
        let response = request.fetch().await.into_app_err("sending external provider request")?;
        if !is_redirect(response.status()) {
            return Ok(response);
        }
        if redirects == MAX_REDIRECTS {
            return Err(app_err!("external provider redirect limit exceeded"));
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| app_err!("external provider returned a redirect without Location"))?;
        let next = validate_http_url(current.join(location).into_app_err("resolving provider redirect")?)?;
        if next.origin() != initial_origin {
            authorization = None;
        }
        current = next;
    }
    unreachable!("the redirect loop returns from every path")
}

/// Validates one provider URL before it reaches the transport.
pub(crate) fn validate_http_url(url: Url) -> Result<Url, ohno::AppError> {
    if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
        Ok(url)
    } else {
        Err(app_err!("external provider URL must use HTTP or HTTPS"))
    }
}

const fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}
