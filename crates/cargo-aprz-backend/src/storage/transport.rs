// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;

use fetch::tokio::TokioDeps;
use fetch::{HttpClient, HttpResponse, Method};
use ohno::{IntoAppError, app_err};
use url::Url;

use crate::storage::StorageAuth;
use crate::storage::auth::StorageService;

/// Shared HTTP execution and authentication for Azure Storage requests.
#[derive(Clone)]
pub(crate) struct StorageTransport {
    client: HttpClient,
    auth: StorageAuth,
    account: String,
    service: StorageService,
}

impl StorageTransport {
    pub(crate) fn new(auth: StorageAuth, account: String, service: StorageService) -> Self {
        let client = HttpClient::builder_tokio(TokioDeps::default())
            .tls_options(fetch::tls::TlsOptions::new_rustls())
            .insecure_allow_http()
            .build();
        Self {
            client,
            auth,
            account,
            service,
        }
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        url: Url,
        headers: BTreeMap<String, String>,
        body: Option<bytes::Bytes>,
    ) -> Result<HttpResponse, ohno::AppError> {
        let headers = self
            .auth
            .headers(
                method.clone(),
                &url,
                &self.account,
                self.service,
                &headers,
                body.as_ref().map(bytes::Bytes::len),
            )
            .await?;
        let mut request = self.client.request(method, url.as_str());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            request = request.bytes(body);
        }
        let response = request.fetch().await.into_app_err("sending Azure Storage request")?;
        if response.status() == fetch::StatusCode::FORBIDDEN {
            let body = response.into_body().into_bytes().await?.to_bytes();
            return Err(app_err!("Azure Storage authorization failed: {}", String::from_utf8_lossy(&body)));
        }
        Ok(response)
    }
}

impl core::fmt::Debug for StorageTransport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StorageTransport")
            .field("account", &self.account)
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

pub(crate) fn require_status(response: &HttpResponse, expected: impl Fn(fetch::StatusCode) -> bool) -> Result<(), ohno::AppError> {
    if expected(response.status()) {
        Ok(())
    } else {
        Err(app_err!("Azure Storage request failed with status {}", response.status().as_u16()))
    }
}
