// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::Arc;

use cargo_aprz_backend::workers::providers::{CanonicalRepoCloneUrlResolver, ProviderClient, ProviderConfig};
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
