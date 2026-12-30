// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::pin::Pin;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use azure_core::credentials::{AccessToken, TokenCredential};
use azure_core::http::{ClientOptions, Transport};
use azure_core::time::OffsetDateTime;
use azure_identity::{DeveloperToolsCredential, ManagedIdentityCredential, ManagedIdentityCredentialOptions, UserAssignedId};
use base64::Engine;
use fetch::tokio::TokioDeps;
use fetch::{HttpClient, Method};
use jiff::Timestamp;
use ohno::app_err;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use url::Url;

const STORAGE_API_VERSION: &str = "2023-11-03";
const STORAGE_SCOPE: &str = "https://storage.azure.com/.default";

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
    state: Arc<Mutex<TokenState>>,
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
            state: Arc::new(Mutex::new(TokenState::default())),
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
            // Holding this mutex through credential acquisition serializes initialization
            // and refresh so the credential and cached token always advance together.
            let mut state = self.state.lock().await;
            let now_with_skew = OffsetDateTime::now_utc() + azure_core::time::Duration::minutes(5);
            if let Some(token) = state.token.as_ref()
                && token.expires_on > now_with_skew
            {
                return Ok(token.token.secret().to_owned());
            }

            let token = if let Some(credential) = state.credential.as_ref() {
                credential
                    .get_token(&[STORAGE_SCOPE], None)
                    .await
                    .map_err(|cause| app_err!("acquiring Azure Storage access token: {cause}"))?
            } else {
                let (credential, token) = initialize_credential(self.client.clone()).await?;
                state.credential = Some(credential);
                token
            };
            state.token = Some(token);
            Ok(state
                .token
                .as_ref()
                .expect("token is stored immediately before it is read")
                .token
                .secret()
                .to_owned())
        })
    }
}

#[derive(Default)]
struct TokenState {
    credential: Option<Arc<dyn TokenCredential>>,
    token: Option<AccessToken>,
}

impl core::fmt::Debug for TokenState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TokenState")
            .field("credential_initialized", &self.credential.is_some())
            .field("token_cached", &self.token.is_some())
            .finish()
    }
}

async fn initialize_credential(client: HttpClient) -> Result<(Arc<dyn TokenCredential>, AccessToken), ohno::AppError> {
    let transport = Transport::new(fetch_azure::HttpClient::from(client).into());
    let client_options = ClientOptions {
        transport: Some(transport),
        ..ClientOptions::default()
    };
    let user_assigned_id = std::env::var("AZURE_CLIENT_ID")
        .ok()
        .filter(|client_id| !client_id.is_empty())
        .map(UserAssignedId::ClientId);
    let options = ManagedIdentityCredentialOptions {
        user_assigned_id,
        client_options,
    };
    let managed_identity =
        ManagedIdentityCredential::new(Some(options)).map_err(|cause| app_err!("constructing managed identity credential: {cause}"))?;
    let endpoint_is_configured = std::env::var_os("IDENTITY_ENDPOINT").is_some() || std::env::var_os("MSI_ENDPOINT").is_some();

    match managed_identity.get_token(&[STORAGE_SCOPE], None).await {
        Ok(token) => Ok((managed_identity, token)),
        Err(cause) if endpoint_is_configured => Err(app_err!("acquiring managed identity token: {cause}")),
        Err(_) => {
            let credential =
                DeveloperToolsCredential::new(None).map_err(|cause| app_err!("constructing developer tools credential: {cause}"))?;
            let token = credential
                .get_token(&[STORAGE_SCOPE], None)
                .await
                .map_err(|cause| app_err!("acquiring developer tools credential token: {cause}"))?;
            Ok((credential, token))
        }
    }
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

const AZURITE_KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
