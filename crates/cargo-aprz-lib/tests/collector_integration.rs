// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))]

use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::Arc;

use cargo_aprz_lib::internals::facts::{BugLabelMatcher, Collector, CrateRef, Progress};
use cargo_aprz_protocol::{
    AdvisoryCountsPayload, CodePayload, CoveragePayload, CrateCatalogPayload, DocsPayload, GitPayload, HostingPayload, OwnerPayload,
    OwnerPayloadKind, RepoSpec, StatusEnvelope, VersionCatalogPayload,
};
use wiremock::matchers::{method, path as path_matcher};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Debug)]
struct NoOpProgress;

impl Progress for NoOpProgress {
    fn set_phase(&self, _phase: &str) {}
    fn set_determinate(&self, _callback: Box<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>) {}
    fn set_indeterminate(&self, _callback: Box<dyn Fn() -> String + Send + Sync + 'static>) {}
    fn println(&self, _message: &str) {}
    fn done(&self) {}
}

#[tokio::test]
async fn collector_retrieves_both_fact_waves() {
    let server = MockServer::start().await;
    mount_catalog_fixtures(&server).await;
    mount(
        &server,
        "/v1/crates/serde/1.0.228/code",
        StatusEnvelope::ready(CodePayload {
            source_files_analyzed: 10,
            source_files_with_errors: 0,
            production_lines: 1_000,
            test_lines: 500,
            comment_lines: 200,
            unsafe_count: 2,
            example_count: 3,
        }),
    )
    .await;
    mount(
        &server,
        "/v1/crates/serde/1.0.228/docs",
        StatusEnvelope::ready(DocsPayload {
            doc_coverage_percentage: 98.0,
            public_api_elements: 100,
            undocumented_elements: 2,
            examples_in_docs: 20,
            has_crate_level_docs: true,
            broken_doc_links: 0,
        }),
    )
    .await;
    mount(
        &server,
        "/v1/repos/github.com/serde-rs/serde/git",
        StatusEnvelope::ready(GitPayload {
            contributors: 50,
            commits_last_90_days: 10,
            commits_last_180_days: 20,
            commits_last_365_days: 40,
            commit_count: 1_000,
            first_commit_at: 1,
            last_commit_at: 5,
            workflows_detected: true,
            miri_detected: true,
            clippy_detected: true,
        }),
    )
    .await;
    mount(
        &server,
        "/v1/repos/github.com/serde-rs/serde/hosting",
        StatusEnvelope::ready(HostingPayload {
            collected_at: 10,
            stars: 10_000,
            forks: 2_000,
            subscribers: 300,
            label_table: Vec::new(),
            issues: Vec::new(),
            pull_requests: Vec::new(),
        }),
    )
    .await;
    mount(
        &server,
        "/v1/repos/github.com/serde-rs/serde/coverage",
        StatusEnvelope::ready(CoveragePayload {
            code_coverage_percentage: 95.0,
        }),
    )
    .await;

    let collector = Collector::new(
        url::Url::parse(&server.uri()).unwrap(),
        Duration::from_secs(10),
        Arc::new(BugLabelMatcher::default()),
        NoOpProgress,
    );
    let facts = collector
        .collect(&[CrateRef::new("serde", None)], false)
        .await
        .unwrap()
        .next()
        .unwrap();

    assert_eq!(facts.crate_spec.version().to_string(), "1.0.228");
    assert!(facts.crates_data.is_found());
    assert!(facts.code_data.is_found());
    assert!(facts.git_data.is_found());
    assert!(facts.hosting_data.is_found());
    assert!(facts.coverage_data.is_found());
    assert!(facts.docs_data.is_found());
}

/// Mounts the catalog responses shared by both fact-collection waves.
async fn mount_catalog_fixtures(server: &MockServer) {
    mount(
        server,
        "/v1/crates/serde",
        StatusEnvelope::ready(CrateCatalogPayload {
            name: "serde".to_owned(),
            created_at: 1,
            updated_at: 2,
            repository: Some("https://github.com/serde-rs/serde".to_owned()),
            categories: Vec::new(),
            keywords: vec!["serialization".to_owned()],
            owners: vec![OwnerPayload {
                login: "serde-rs".to_owned(),
                kind: OwnerPayloadKind::Team,
                name: None,
            }],
            monthly_downloads: Vec::new(),
            downloads: 1_000,
            dependents: 20,
            versions_last_90_days: 1,
            versions_last_180_days: 2,
            versions_last_365_days: 3,
            total_advisories: AdvisoryCountsPayload::default(),
            latest_version: "1.0.228".to_owned(),
            catalog_updated_at: 3,
        }),
    )
    .await;
    let repo_url = url::Url::parse("https://github.com/serde-rs/serde").expect("fixture repository URL must be valid");
    let repo = RepoSpec::parse(&repo_url).expect("fixture repository URL must have a supported repository shape");
    mount(
        server,
        "/v1/crates/serde/1.0.228",
        StatusEnvelope::ready(VersionCatalogPayload {
            name: "serde".to_owned(),
            version: "1.0.228".to_owned(),
            description: "Serialization framework".to_owned(),
            homepage: None,
            documentation: None,
            license: "MIT OR Apache-2.0".to_owned(),
            rust_version: "1.56".to_owned(),
            edition: Some("2021".to_owned()),
            features: BTreeMap::default(),
            created_at: 4,
            updated_at: 5,
            yanked: false,
            downloads: 500,
            monthly_downloads: Vec::new(),
            advisories: AdvisoryCountsPayload::default(),
            repo_spec: Some(repo),
        }),
    )
    .await;
}

async fn mount<T: serde::Serialize>(server: &MockServer, path: &'static str, envelope: StatusEnvelope<T>) {
    Mock::given(method("GET"))
        .and(path_matcher(path))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope))
        .mount(server)
        .await;
}
