// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs::File;
use std::sync::Arc;

use cargo_aprz_backend::workers::providers::{CanonicalRepoCloneUrlResolver, ProviderClient, ProviderConfig};
use fetch::tokio::TokioDeps;
use fetch::{HttpClient, Method, StatusCode};
use flate2::read::MultiGzDecoder;
use url::Url;

const VERSION: &str = "1.0.228";
const CRATE: &str = "serde";
const REPO: &str = "https://github.com/serde-rs/serde";

fn enabled() -> bool {
    std::env::var("ENABLE_UPSTREAM_TESTS").as_deref() == Ok("1")
}

fn config() -> ProviderConfig {
    ProviderConfig {
        crates_download_base_url: Url::parse("https://static.crates.io/crates").expect("crates URL"),
        docs_rs_base_url: Url::parse("https://docs.rs").expect("docs URL"),
        github_base_url: Url::parse("https://api.github.com").expect("GitHub URL"),
        codeberg_base_url: Url::parse("https://codeberg.org/api/v1").expect("Codeberg URL"),
        codecov_base_url: Url::parse("https://api.codecov.io").expect("Codecov URL"),
        repo_clone_url_resolver: Arc::new(CanonicalRepoCloneUrlResolver),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_code_contract() {
    if !enabled() {
        return;
    }
    let payload = cargo_aprz_backend::workers::providers::code::collect(&ProviderClient::new(), &config(), &format!("{CRATE}@{VERSION}"))
        .await
        .expect("published crate remains analyzable");
    assert!(payload.source_files_analyzed > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_docs_contract() {
    if !enabled() {
        return;
    }
    let payload = cargo_aprz_backend::workers::providers::docs::collect(&ProviderClient::new(), &config(), &format!("{CRATE}@{VERSION}"))
        .await
        .expect("docs.rs rustdoc JSON remains analyzable");
    assert!(payload.public_api_elements > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_git_contract() {
    if !enabled() {
        return;
    }
    let payload = cargo_aprz_backend::workers::providers::git::collect(&config(), REPO, jiff::Timestamp::now().as_second())
        .await
        .expect("canonical repository remains cloneable");
    assert!(payload.commit_count > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_hosting_contract() {
    if !enabled() {
        return;
    }
    let outcome = cargo_aprz_backend::workers::providers::hosting::collect(
        &ProviderClient::new(),
        &config(),
        None,
        REPO,
        jiff::Timestamp::now().as_second(),
    )
    .await
    .expect("GitHub hosting contract remains readable");
    let cargo_aprz_backend::workers::providers::hosting::HostingOutcome::Ready(payload) = outcome else {
        panic!("live hosting request unexpectedly rate limited");
    };
    assert!(payload.stars > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_coverage_contract() {
    if !enabled() {
        return;
    }
    let result = cargo_aprz_backend::workers::providers::coverage::collect(&ProviderClient::new(), &config(), REPO).await;
    match result {
        Ok(payload) => assert!((0.0..=100.0).contains(&payload.code_coverage_percentage)),
        Err(error) => assert!(
            error.to_string().contains("does not contain a coverage percentage"),
            "unexpected Codecov contract failure: {error}"
        ),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_codeberg_hosting_contract() {
    if !enabled() {
        return;
    }
    let outcome = cargo_aprz_backend::workers::providers::hosting::collect(
        &ProviderClient::new(),
        &config(),
        None,
        "https://codeberg.org/forgejo/forgejo",
        jiff::Timestamp::now().as_second(),
    )
    .await
    .expect("Codeberg hosting contract remains readable");
    let cargo_aprz_backend::workers::providers::hosting::HostingOutcome::Ready(payload) = outcome else {
        panic!("Codeberg hosting request unexpectedly rate limited");
    };
    assert!(payload.stars > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_rustsec_advisory_db_contract() {
    if !enabled() {
        return;
    }
    let client = http_client();
    let mut archive_url = Url::parse("https://github.com/rustsec/advisory-db/archive/refs/heads/main.tar.gz").expect("RustSec archive URL");
    let mut redirects = 0;
    let response = loop {
        let response = client
            .get(archive_url.as_str())
            .fetch()
            .await
            .expect("RustSec advisory archive downloads");
        if !response.status().is_redirection() {
            break response;
        }
        redirects += 1;
        assert!(redirects <= 10, "RustSec archive redirected more than 10 times");
        let location = response
            .headers()
            .get("location")
            .and_then(|location| location.to_str().ok())
            .expect("redirect contains a Location header");
        archive_url = archive_url.join(location).expect("redirect Location is a valid URL reference");
    };
    assert_eq!(response.status(), StatusCode::OK);
    let archive = response
        .into_body()
        .into_bytes()
        .await
        .expect("RustSec advisory archive reads")
        .to_bytes();
    let work = tempfile::tempdir().expect("RustSec extraction directory");
    let archive_path = work.path().join("rustsec.tar.gz");
    std::fs::write(&archive_path, archive).expect("RustSec archive writes");
    let decoder = MultiGzDecoder::new(File::open(&archive_path).expect("RustSec archive opens"));
    tar::Archive::new(decoder).unpack(work.path()).expect("RustSec archive extracts");
    let root = std::fs::read_dir(work.path())
        .expect("RustSec extraction lists")
        .filter_map(Result::ok)
        .find(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .expect("RustSec database root exists")
        .path();
    let database = rustsec::database::Database::open(&root).expect("RustSec database opens");
    assert!(database.iter().next().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn live_crates_io_db_dump_head_contract() {
    if !enabled() {
        return;
    }
    let response = http_client()
        .request(Method::HEAD, "https://static.crates.io/db-dump.tar.gz")
        .fetch()
        .await
        .expect("crates.io dump HEAD succeeds");
    assert_eq!(response.status(), StatusCode::OK);
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_default();
    assert!(content_length > 0);
    assert!(
        response.headers().contains_key("etag") || response.headers().contains_key("last-modified"),
        "crates.io dump exposes a cache validator"
    );
}

fn http_client() -> HttpClient {
    HttpClient::builder_tokio(TokioDeps::default())
        .tls_options(fetch::tls::TlsOptions::new_rustls())
        .build()
}
