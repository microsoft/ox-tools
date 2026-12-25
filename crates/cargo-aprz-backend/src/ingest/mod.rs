// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Catalog ingestion role startup.

mod catalog;
mod framed;
mod rustsec;
mod source;

use std::collections::BTreeMap;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Buf;
pub use catalog::CatalogIndex;
use fetch::{HeaderValue, HttpClient, StatusCode};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use jiff::Timestamp;
use ohno::{IntoAppError, app_err};
use percent_encoding::percent_decode_str;
use tokio::io::AsyncWriteExt;
use url::Url;

use crate::config::IngestOptions;
use crate::storage::fact_store_from_options;

static NEXT_GENERATION_ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Runs one complete daily Catalog ingestion.
pub(crate) async fn run(options: &IngestOptions) -> Result<(), ohno::AppError> {
    let store = fact_store_from_options(&options.storage)?;
    store.ensure_schema().await?;
    ingest_with_store(options, &store).await
}

/// Ingests both bulk inputs and atomically publishes their generation.
///
/// # Errors
///
/// Returns an error when an input, catalog validation, or Storage operation fails.
pub async fn ingest_with_store(options: &IngestOptions, store: &crate::storage::FactStore) -> Result<(), ohno::AppError> {
    tracing::info!("run-ingest started");
    let client = crate::http::client();
    let work = tempfile::Builder::new()
        .prefix("cargo-aprz-ingest-")
        .tempdir_in(std::env::temp_dir())
        .into_app_err("creating ingest work directory")?;
    let crates_archive = work.path().join("crates.tar.gz");
    let rustsec_archive = work.path().join("rustsec.tar.gz");
    let crates_fingerprint = download(&client, options.crates_dump_url.as_str(), &crates_archive).await?;
    let rustsec_fingerprint = download(&client, options.rustsec_archive_url.as_str(), &rustsec_archive).await?;
    let timestamp = Timestamp::now();
    let published_at = timestamp.as_second();
    let source = source::CratesSource::parse(&crates_archive, published_at, &options.filter_crates)?;
    let rustsec = rustsec::RustSecIndex::open(&rustsec_archive)?;
    let generation_id = generation_id(timestamp, &crates_fingerprint, &rustsec_fingerprint, &options.filter_crates);
    let files = source.assemble(
        &crates_archive,
        work.path(),
        generation_id.clone(),
        crates_fingerprint,
        rustsec_fingerprint,
        &rustsec,
    )?;
    store
        .publish_catalog_generation_from_files(&generation_id, published_at, &files)
        .await?;
    tracing::info!(generation_id = %generation_id, "run-ingest finished");
    Ok(())
}

async fn download(client: &HttpClient, url: &str, destination: &std::path::Path) -> Result<String, ohno::AppError> {
    let mut current = Url::parse(url).into_app_err("parsing Catalog input URL")?;
    let mut authorization = take_url_authorization(&mut current);
    let authorization = authorization
        .take()
        .map(|value| {
            HeaderValue::from_str(&value).map(|mut header| {
                header.set_sensitive(true);
                header
            })
        })
        .transpose()
        .into_app_err("encoding Catalog input authorization")?;
    let response = crate::http::get(client, current, BTreeMap::new(), authorization).await?;
    if response.status() != StatusCode::OK {
        return Err(app_err!("Catalog input {url} returned HTTP {}", response.status().as_u16()));
    }
    let file = File::create(destination).into_app_err("creating Catalog input file")?;
    let mut output = tokio::fs::File::from_std(file);
    let mut fingerprint = blake3::Hasher::new();
    let mut stream = std::pin::pin!(response.into_body().into_data_stream());
    while let Some(chunk) = stream.next().await {
        let mut chunk = chunk.into_app_err("reading Catalog input response")?;
        let bytes = chunk.copy_to_bytes(chunk.remaining());
        fingerprint.update(&bytes);
        output.write_all(&bytes).await.into_app_err("streaming Catalog input to disk")?;
    }
    output.flush().await.into_app_err("flushing Catalog input")?;
    Ok(fingerprint.finalize().to_hex().to_string())
}

fn take_url_authorization(url: &mut Url) -> Option<String> {
    let has_credentials = !url.username().is_empty() || url.password().is_some();
    if !has_credentials {
        return None;
    }
    let authorization = match (
        percent_decode_str(url.username()).decode_utf8(),
        percent_decode_str(url.password().unwrap_or_default()).decode_utf8(),
    ) {
        (Ok(username), Ok(password)) => {
            let credentials = STANDARD.encode(format!("{username}:{password}"));
            Some(format!("Basic {credentials}"))
        }
        _ => None,
    };
    url.set_username("").expect("removing URL credentials cannot fail for an HTTP URL");
    url.set_password(None)
        .expect("removing URL credentials cannot fail for an HTTP URL");
    authorization
}

fn generation_id(timestamp: Timestamp, crates_fingerprint: &str, rustsec_fingerprint: &str, filters: &[String]) -> String {
    let mut identity = blake3::Hasher::new();
    identity.update(crates_fingerprint.as_bytes());
    identity.update(rustsec_fingerprint.as_bytes());
    for filter in filters {
        identity.update(filter.to_ascii_lowercase().as_bytes());
        identity.update(&[0]);
    }
    let input_hash = identity.finalize().to_hex();
    // Relaxed ordering only coordinates this in-process uniqueness counter; no other state depends on the counter.
    let attempt = NEXT_GENERATION_ATTEMPT.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}-{}-{attempt}-{}",
        timestamp.as_second(),
        timestamp.subsec_nanosecond(),
        &input_hash[..32]
    )
}
