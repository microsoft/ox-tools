// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{Buf, Bytes};
use fetch::{Method, StatusCode};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use ohno::{IntoAppError, app_err};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;
use xmlparser::{Token, Tokenizer};

use crate::storage::auth::{StorageAuth, StorageService};
use crate::storage::endpoints::StorageEndpoints;
use crate::storage::transport::{StorageTransport, require_status};

/// Chunk size used when staging large files as Azure Block Blobs.
const STAGED_BLOCK_SIZE: usize = 8 * 1024 * 1024;
/// Distinguishes uploads that can stage uncommitted blocks for the same Blob.
static NEXT_BLOCK_UPLOAD: AtomicU64 = AtomicU64::new(0);

/// Direct Blob service adapter scoped to one container.
#[derive(Clone, Debug)]
pub struct BlobClient {
    transport: StorageTransport,
    endpoints: StorageEndpoints,
    container: String,
}

impl BlobClient {
    /// Creates a Blob adapter for one validated storage configuration.
    #[must_use]
    pub fn new(endpoints: StorageEndpoints, auth: StorageAuth, container: impl Into<String>) -> Self {
        Self {
            transport: StorageTransport::new(auth, endpoints.account().to_owned(), StorageService::BlobQueue),
            endpoints,
            container: container.into(),
        }
    }

    /// Ensures that the configured container exists.
    pub async fn ensure_container(&self) -> Result<(), ohno::AppError> {
        let mut url = self.endpoints.blob(&self.container);
        url.query_pairs_mut().append_pair("restype", "container");
        let response = self.transport.send(Method::PUT, url, BTreeMap::new(), None).await?;
        require_status(&response, |status| status == StatusCode::CREATED || status == StatusCode::CONFLICT)
    }

    /// Deletes the configured container, including all blobs.
    pub async fn delete_container(&self) -> Result<(), ohno::AppError> {
        let mut url = self.endpoints.blob(&self.container);
        url.query_pairs_mut().append_pair("restype", "container");
        let response = self.transport.send(Method::DELETE, url, BTreeMap::new(), None).await?;
        require_status(&response, |status| {
            status == StatusCode::ACCEPTED || status == StatusCode::NOT_FOUND
        })
    }

    /// Reads one blob, returning `None` when the blob does not exist.
    pub async fn get_blob(&self, path: &str) -> Result<Option<Bytes>, ohno::AppError> {
        self.get_blob_with_etag(path).await.map(|blob| blob.map(|(body, _)| body))
    }

    /// Reads one blob and its `ETag`, returning `None` when the blob does not exist.
    pub async fn get_blob_with_etag(&self, path: &str) -> Result<Option<(Bytes, String)>, ohno::AppError> {
        let url = self.blob_url(path);
        let response = self.transport.send(Method::GET, url, BTreeMap::new(), None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        require_status(&response, |status| status == StatusCode::OK)?;
        let etag = response
            .headers()
            .get("etag")
            .and_then(|header| header.to_str().ok())
            .map(ToOwned::to_owned)
            .ok_or_else(|| app_err!("Blob read response is missing ETag"))?;
        Ok(Some((response.into_body().into_bytes().await?.to_bytes(), etag)))
    }

    /// Streams one Blob to a local file, returning `false` when it does not exist.
    pub async fn download_blob_to_file(&self, path: &str, destination: &Path) -> Result<bool, ohno::AppError> {
        let response = self.transport.send(Method::GET, self.blob_url(path), BTreeMap::new(), None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        require_status(&response, |status| status == StatusCode::OK)?;
        let file = tokio::fs::File::create(destination).await?;
        let mut output = file;
        let mut stream = std::pin::pin!(response.into_body().into_data_stream());
        while let Some(chunk) = stream.next().await {
            let mut chunk = chunk?;
            let chunk = chunk.copy_to_bytes(chunk.remaining());
            output.write_all(&chunk).await?;
        }
        output.flush().await?;
        Ok(true)
    }

    /// Replaces one blob's complete contents.
    pub async fn put_blob(&self, path: &str, body: impl Into<Bytes>) -> Result<(), ohno::AppError> {
        let body = body.into();
        let url = self.blob_url(path);
        let mut headers = BTreeMap::new();
        headers.insert("x-ms-blob-type".to_owned(), "BlockBlob".to_owned());
        headers.insert("content-type".to_owned(), "application/octet-stream".to_owned());
        headers.insert("content-length".to_owned(), body.len().to_string());
        let response = self.transport.send(Method::PUT, url, headers, Some(body)).await?;
        require_status(&response, |status| status == StatusCode::CREATED)
    }

    /// Creates one blob without replacing an existing blob.
    pub async fn put_blob_if_absent(&self, path: &str, body: impl Into<Bytes>) -> Result<bool, ohno::AppError> {
        let body = body.into();
        let url = self.blob_url(path);
        let mut headers = Self::blob_put_headers(body.len());
        headers.insert("if-none-match".to_owned(), "*".to_owned());
        let response = self.transport.send(Method::PUT, url, headers, Some(body)).await?;
        let is_blob_exists_conflict = response.status() == StatusCode::CONFLICT
            && response.headers().get("x-ms-error-code").and_then(|value| value.to_str().ok()) == Some("BlobAlreadyExists");
        if is_blob_exists_conflict || response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(false);
        }
        require_status(&response, |status| status == StatusCode::CREATED)?;
        Ok(true)
    }

    /// Streams one file into an immutable Blob without retaining the file in memory.
    pub async fn put_blob_file_if_absent(&self, path: &str, source: &Path) -> Result<bool, ohno::AppError> {
        self.put_blob_file_if_absent_with_block_size(path, source, STAGED_BLOCK_SIZE).await
    }

    /// Streams blocks using an explicitly bounded chunk size.
    async fn put_blob_file_if_absent_with_block_size(&self, path: &str, source: &Path, block_size: usize) -> Result<bool, ohno::AppError> {
        let mut source = tokio::fs::File::open(source).await?;
        let file_len = source.metadata().await?.len();
        if file_len <= block_size as u64 {
            let mut body = Vec::with_capacity(usize::try_from(file_len).into_app_err("source file is too large")?);
            source.read_to_end(&mut body).await?;
            return self.put_blob_if_absent(path, body).await;
        }

        let upload_nonce = block_upload_nonce();
        let mut block_ids = Vec::new();
        let mut index = 0_u64;
        loop {
            let mut block = vec![0; block_size];
            let mut filled = 0;
            while filled < block_size {
                let count = source.read(&mut block[filled..]).await?;
                if count == 0 {
                    break;
                }
                filled = filled
                    .checked_add(count)
                    .expect("completed bytes cannot exceed the fixed staging buffer");
            }
            if filled == 0 {
                break;
            }
            block.truncate(filled);
            let block_id = staged_block_id(upload_nonce, index);
            block_ids.push(block_id.clone());
            let mut url = self.blob_url(path);
            url.query_pairs_mut().append_pair("comp", "block").append_pair("blockid", &block_id);
            let mut headers = BTreeMap::new();
            headers.insert("content-length".to_owned(), block.len().to_string());
            let response = self.transport.send(Method::PUT, url, headers, Some(block.into())).await?;
            require_status(&response, |status| status == StatusCode::CREATED)?;
            index = index.checked_add(1).ok_or_else(|| app_err!("Blob block index overflow"))?;
            if filled < block_size {
                break;
            }
        }

        let mut body = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
        for block_id in &block_ids {
            body.push_str("<Latest>");
            body.push_str(block_id);
            body.push_str("</Latest>");
        }
        body.push_str("</BlockList>");
        let body = Bytes::from(body);
        let mut url = self.blob_url(path);
        url.query_pairs_mut().append_pair("comp", "blocklist");
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), "application/xml".to_owned());
        headers.insert("content-length".to_owned(), body.len().to_string());
        headers.insert("x-ms-blob-content-type".to_owned(), "application/octet-stream".to_owned());
        headers.insert("if-none-match".to_owned(), "*".to_owned());
        let response = self.transport.send(Method::PUT, url, headers, Some(body)).await?;
        let is_blob_exists_conflict = response.status() == StatusCode::CONFLICT
            && response.headers().get("x-ms-error-code").and_then(|value| value.to_str().ok()) == Some("BlobAlreadyExists");
        if is_blob_exists_conflict || response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(false);
        }
        require_status(&response, |status| status == StatusCode::CREATED)?;
        Ok(true)
    }

    /// Replaces one blob only when its `ETag` still matches `etag`.
    pub async fn put_blob_if_match(&self, path: &str, etag: &str, body: impl Into<Bytes>) -> Result<bool, ohno::AppError> {
        let body = body.into();
        let url = self.blob_url(path);
        let mut headers = Self::blob_put_headers(body.len());
        headers.insert("if-match".to_owned(), etag.to_owned());
        let response = self.transport.send(Method::PUT, url, headers, Some(body)).await?;
        if response.status() == StatusCode::PRECONDITION_FAILED {
            return Ok(false);
        }
        require_status(&response, |status| status == StatusCode::CREATED)?;
        Ok(true)
    }

    fn blob_put_headers(length: usize) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        headers.insert("x-ms-blob-type".to_owned(), "BlockBlob".to_owned());
        headers.insert("content-type".to_owned(), "application/octet-stream".to_owned());
        headers.insert("content-length".to_owned(), length.to_string());
        headers
    }

    /// Deletes one blob, treating an absent blob as already deleted.
    pub async fn delete_blob(&self, path: &str) -> Result<(), ohno::AppError> {
        let response = self
            .transport
            .send(Method::DELETE, self.blob_url(path), BTreeMap::new(), None)
            .await?;
        require_status(&response, |status| {
            status == StatusCode::ACCEPTED || status == StatusCode::NOT_FOUND
        })
    }

    /// Lists every blob name under a prefix.
    pub async fn list_blobs(&self, prefix: &str) -> Result<Vec<String>, ohno::AppError> {
        let mut names = Vec::new();
        let mut marker = None;
        loop {
            let mut url = self.endpoints.blob(&self.container);
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("restype", "container");
                query.append_pair("comp", "list");
                query.append_pair("prefix", prefix);
                if let Some(marker) = marker.as_deref() {
                    query.append_pair("marker", marker);
                }
            }
            let response = self.transport.send(Method::GET, url, BTreeMap::new(), None).await?;
            require_status(&response, |status| status == StatusCode::OK)?;
            let body = response.into_body().into_bytes().await?.to_bytes();
            let text = core::str::from_utf8(&body)?;
            let page = parse_blob_list(text)?;
            names.extend(page.names);
            marker = page.next_marker;
            if marker.is_none() {
                return Ok(names);
            }
        }
    }

    fn blob_url(&self, path: &str) -> Url {
        self.endpoints.blob(&format!("{}/{}", self.container, path.trim_start_matches('/')))
    }
}

/// Derives a process-unique prefix for every uncommitted block in one upload.
fn block_upload_nonce() -> [u8; 16] {
    let random = RandomState::new().build_hasher().finish();
    // The counter only contributes uniqueness; no other state is published through it.
    let sequence = NEXT_BLOCK_UPLOAD.fetch_add(1, Ordering::Relaxed);
    let mut hasher = blake3::Hasher::new();
    hasher.update(&random.to_le_bytes());
    hasher.update(&sequence.to_le_bytes());
    hasher.finalize().as_bytes()[..16]
        .try_into()
        .expect("Blake3 hash prefix is always sixteen bytes")
}

/// Encodes an upload-specific fixed-length identifier for one staged block.
fn staged_block_id(nonce: [u8; 16], index: u64) -> String {
    let mut bytes = [0_u8; 24];
    bytes[..16].copy_from_slice(&nonce);
    bytes[16..].copy_from_slice(&index.to_be_bytes());
    STANDARD.encode(bytes)
}

struct BlobList {
    names: Vec<String>,
    next_marker: Option<String>,
}

fn parse_blob_list(xml: &str) -> Result<BlobList, ohno::AppError> {
    let mut names = Vec::new();
    let mut marker = None;
    let mut field = None;
    for token in Tokenizer::from(xml) {
        let token = token.map_err(|cause| app_err!("invalid Blob list XML: {cause}"))?;
        match token {
            Token::ElementStart { local, .. } => field = Some(local.as_str()),
            Token::Text { text } => match field {
                Some("Name") => names.push(text.as_str().to_owned()),
                Some("NextMarker") if !text.as_str().is_empty() => {
                    marker = Some(text.as_str().to_owned());
                }
                _ => {}
            },
            Token::ElementEnd {
                end: xmlparser::ElementEnd::Close(_, _),
                ..
            }
            | Token::ElementEnd {
                end: xmlparser::ElementEnd::Empty,
                ..
            } => field = None,
            _ => {}
        }
    }
    Ok(BlobList {
        names,
        next_marker: marker,
    })
}
