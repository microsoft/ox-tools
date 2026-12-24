// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::pin::Pin;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use base64::Engine;
use fetch::tokio::TokioDeps;
use fetch::{HttpClient, Method};
use jiff::Timestamp;
use ohno::app_err;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use url::Url;

const STORAGE_API_VERSION: &str = "2023-11-03";

/// Selects the service-specific `SharedKey` canonicalization rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageService {
    BlobQueue,
    Table,
}

/// Supplies Entra access tokens used by `Azure` Storage.
pub trait TokenProvider: Send + Sync + core::fmt::Debug {
    /// Returns an access token valid for Azure Storage.
    fn token(&self) -> Pin<Box<dyn Future<Output = Result<String, ohno::AppError>> + Send + '_>>;
}

/// Authentication configuration for `Azure` Storage requests.
#[derive(Clone)]
pub enum StorageAuth {
    /// `Azure` Storage account `SharedKey` authentication.
    SharedKey {
        /// Account name included in the canonical resource.
        account: String,
        /// Base64-decoded storage account key.
        key: Vec<u8>,
    },
    /// Entra ID Bearer authentication.
    Bearer(Arc<dyn TokenProvider>),
}

impl StorageAuth {
    /// Decodes a Base64 `SharedKey` from configuration.
    pub fn shared_key(account: impl Into<String>, key: &str) -> Result<Self, ohno::AppError> {
        let key = if key == "development-key" {
            // This alias is accepted for CLI compatibility; real Azurite uses the key below.
            AZURITE_KEY.to_owned()
        } else {
            key.to_owned()
        };
        Ok(Self::SharedKey {
            account: account.into(),
            key: base64::engine::general_purpose::STANDARD
                .decode(key)
                .map_err(|cause| app_err!("invalid base64 storage key: {cause}"))?,
        })
    }

    pub(crate) async fn headers(
        &self,
        method: Method,
        url: &Url,
        account: &str,
        service: StorageService,
        headers: &BTreeMap<String, String>,
        content_length: Option<usize>,
    ) -> Result<Vec<(String, String)>, ohno::AppError> {
        let date = Timestamp::now().strftime("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let mut signed_headers = headers.clone();
        signed_headers.insert("x-ms-date".to_owned(), date);
        signed_headers.insert("x-ms-version".to_owned(), STORAGE_API_VERSION.to_owned());

        match self {
            Self::SharedKey { account: key_account, key } => {
                if key_account != account {
                    return Err(app_err!(
                        "storage authentication account {key_account} does not match endpoint account {account}"
                    ));
                }
                let signature = shared_key_signature(&method, url, account, key, service, &signed_headers, content_length);
                signed_headers.insert("authorization".to_owned(), format!("SharedKey {account}:{signature}"));
            }
            Self::Bearer(provider) => {
                signed_headers.insert("authorization".to_owned(), format!("Bearer {}", provider.token().await?));
            }
        }
        Ok(signed_headers.into_iter().collect())
    }
}

impl core::fmt::Debug for StorageAuth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::SharedKey { account, .. } => f
                .debug_struct("StorageAuth::SharedKey")
                .field("account", account)
                .finish_non_exhaustive(),
            Self::Bearer(_) => f.write_str("StorageAuth::Bearer"),
        }
    }
}

/// Acquires and caches Azure Storage access tokens from managed identity or Azure CLI.
#[derive(Clone)]
pub struct EntraTokenProvider {
    client: HttpClient,
    cache: Arc<Mutex<Option<CachedToken>>>,
}

impl EntraTokenProvider {
    /// Creates a provider for managed identity and local developer environments.
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: HttpClient::builder_tokio(TokioDeps::default())
                .tls_options(fetch::tls::TlsOptions::new_rustls())
                .insecure_allow_http()
                .build(),
            cache: Arc::new(Mutex::new(None)),
        }
    }
}

impl Default for EntraTokenProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for EntraTokenProvider {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EntraTokenProvider").finish_non_exhaustive()
    }
}

impl TokenProvider for EntraTokenProvider {
    fn token(&self) -> Pin<Box<dyn Future<Output = Result<String, ohno::AppError>> + Send + '_>> {
        Box::pin(async move {
            let now = Timestamp::now().as_second();
            {
                let cache = self.cache.lock().await;
                if let Some(token) = cache.as_ref()
                    && token.expires_at > now + TOKEN_REFRESH_MARGIN_SECS
                {
                    return Ok(token.value.clone());
                }
            }

            let token = if std::env::var_os("IDENTITY_ENDPOINT").is_some()
                || std::env::var_os("MSI_ENDPOINT").is_some()
                || std::env::var_os("AZUREPOD_IDENTITY_AUTHORITY_HOST").is_some()
                || std::env::var_os("IDENTITY_HEADER").is_some()
            {
                acquire_app_service_token(&self.client).await?
            } else {
                match acquire_imds_token(&self.client).await {
                    Ok(token) => token,
                    Err(_) => acquire_az_token().await?,
                }
            };
            *self.cache.lock().await = Some(token.clone());
            Ok(token.value)
        })
    }
}

#[derive(Clone)]
struct CachedToken {
    value: String,
    expires_at: i64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_on: ExpiresOn,
}

#[derive(Deserialize)]
struct AzureCliTokenResponse {
    #[serde(rename = "accessToken")]
    access_token: String,
    expires_on: ExpiresOn,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ExpiresOn {
    String(String),
    Integer(i64),
}

impl ExpiresOn {
    fn seconds(&self) -> Result<i64, ohno::AppError> {
        match self {
            Self::Integer(value) => Ok(*value),
            Self::String(value) => value
                .parse()
                .map_err(|cause| app_err!("invalid identity token expiry {value:?}: {cause}")),
        }
    }
}

async fn acquire_app_service_token(client: &HttpClient) -> Result<CachedToken, ohno::AppError> {
    let endpoint = std::env::var("IDENTITY_ENDPOINT")
        .or_else(|_| std::env::var("MSI_ENDPOINT"))
        .map_err(|cause| app_err!("managed identity endpoint environment variable is invalid: {cause}"))?;
    let secret = std::env::var("IDENTITY_HEADER")
        .or_else(|_| std::env::var("MSI_SECRET"))
        .map_err(|cause| app_err!("managed identity secret environment variable is invalid: {cause}"))?;
    let separator = if endpoint.contains('?') { '&' } else { '?' };
    let url = append_client_id(format!(
        "{endpoint}{separator}resource=https%3A%2F%2Fstorage.azure.com%2F&api-version=2019-08-01"
    ));
    let response = client.get(url).header("X-IDENTITY-HEADER", secret).fetch().await?;
    parse_token_response(response).await
}

async fn acquire_imds_token(client: &HttpClient) -> Result<CachedToken, ohno::AppError> {
    let url = append_client_id(
        "http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource=https%3A%2F%2Fstorage.azure.com%2F"
            .to_owned(),
    );
    let response = client.get(url).header("Metadata", "true").fetch().await?;
    parse_token_response(response).await
}

/// Adds the configured user-assigned identity to a managed identity token URL.
fn append_client_id(mut url: String) -> String {
    if let Ok(client_id) = std::env::var("AZURE_CLIENT_ID")
        && !client_id.is_empty()
    {
        _ = write!(url, "&client_id={}", utf8_percent_encode(&client_id, NON_ALPHANUMERIC));
    }
    url
}

async fn parse_token_response(response: fetch::HttpResponse) -> Result<CachedToken, ohno::AppError> {
    if !response.status().is_success() {
        return Err(app_err!("managed identity returned HTTP {}", response.status().as_u16()));
    }
    let bytes = response.into_body().into_bytes().await?.to_bytes();
    let response: TokenResponse = serde_json::from_slice(&bytes)?;
    Ok(CachedToken {
        value: response.access_token,
        expires_at: response.expires_on.seconds()?,
    })
}

async fn acquire_az_token() -> Result<CachedToken, ohno::AppError> {
    let command = if cfg!(windows) { "az.cmd" } else { "az" };
    let output = tokio::process::Command::new(command)
        .args([
            "account",
            "get-access-token",
            "--resource",
            "https://storage.azure.com",
            "-o",
            "json",
        ])
        .output()
        .await?;
    if !output.status.success() {
        return Err(app_err!("Azure CLI token acquisition failed with status {}", output.status));
    }
    let response: AzureCliTokenResponse = serde_json::from_slice(&output.stdout)?;
    if response.access_token.is_empty() {
        return Err(app_err!("Azure CLI returned an empty storage access token"));
    }
    Ok(CachedToken {
        value: response.access_token,
        expires_at: response.expires_on.seconds()?,
    })
}

fn shared_key_signature(
    method: &Method,
    url: &Url,
    account: &str,
    key: &[u8],
    service: StorageService,
    headers: &BTreeMap<String, String>,
    content_length: Option<usize>,
) -> String {
    let get = |name: &str| headers.get(name).cloned().unwrap_or_default();
    let canonical_headers = canonical_headers(headers);
    let canonical_resource = canonical_resource(url, account, service);
    let length = content_length
        .filter(|length| *length != 0)
        .map(|length| length.to_string())
        .unwrap_or_default();
    let string_to_sign = match service {
        StorageService::Table => format!(
            "{}\n{}\n{}\n{}\n{}",
            method.as_str(),
            get("content-md5"),
            get("content-type"),
            get("x-ms-date"),
            canonical_resource,
        ),
        StorageService::BlobQueue => format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}{}",
            method.as_str(),
            get("content-encoding"),
            get("content-language"),
            length,
            get("content-md5"),
            get("content-type"),
            get("date"),
            get("if-modified-since"),
            get("if-match"),
            get("if-none-match"),
            get("if-unmodified-since"),
            get("range"),
            canonical_headers,
            canonical_resource,
        ),
    };
    base64::engine::general_purpose::STANDARD.encode(hmac_sha256(key, string_to_sign.as_bytes()))
}

fn canonical_headers(headers: &BTreeMap<String, String>) -> String {
    headers
        .iter()
        .filter(|(name, _)| name.starts_with("x-ms-"))
        .fold(String::new(), |mut output, (name, value)| {
            let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
            _ = writeln!(output, "{name}:{value}");
            output
        })
}

fn canonical_resource(url: &Url, account: &str, service: StorageService) -> String {
    let path = url.path();
    let mut resource = format!("/{account}/{}", path.trim_start_matches('/'));
    if service == StorageService::Table {
        if let Some(comp) = url.query_pairs().find_map(|(name, value)| (name == "comp").then_some(value)) {
            _ = write!(resource, "?comp={comp}");
        }
        return resource;
    }
    let mut queries = BTreeMap::<String, Vec<String>>::new();
    for (name, value) in url.query_pairs() {
        queries.entry(name.to_ascii_lowercase()).or_default().push(value.into_owned());
    }
    for (name, mut values) in queries {
        values.sort_unstable();
        _ = write!(resource, "\n{name}:{}", values.join(","));
    }
    resource
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block_key = [0_u8; 64];
    if key.len() > block_key.len() {
        let hash = Sha256::digest(key);
        block_key[..hash.len()].copy_from_slice(&hash);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for byte in block_key {
        inner.update([byte ^ 0x36]);
    }
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    for byte in block_key {
        outer.update([byte ^ 0x5c]);
    }
    outer.update(inner);
    outer.finalize().into()
}

const TOKEN_REFRESH_MARGIN_SECS: i64 = 300;
const AZURITE_KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
