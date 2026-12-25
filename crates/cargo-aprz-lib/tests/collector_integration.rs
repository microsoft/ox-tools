// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))]

use core::time::Duration;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

type ProgressCallback = Arc<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>;

/// Records progress callbacks so integration tests can inspect their live values.
#[derive(Clone)]
struct RecordingProgress {
    state: Arc<Mutex<RecordingProgressState>>,
    done_calls: Arc<AtomicUsize>,
}

/// Owns the phase-local callback and snapshots captured at meaningful transitions.
struct RecordingProgressState {
    phase: String,
    callback: Option<ProgressCallback>,
    snapshots: Vec<(String, u64, u64, String)>,
}

impl RecordingProgress {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RecordingProgressState {
                phase: String::new(),
                callback: None,
                snapshots: Vec::new(),
            })),
            done_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn latest(&self, phase: &str) -> Option<(u64, u64, String)> {
        self.state
            .lock()
            .expect("progress state lock is not poisoned")
            .snapshots
            .iter()
            .rev()
            .find(|sample| sample.0 == phase)
            .map(|sample| (sample.1, sample.2, sample.3.clone()))
    }

    fn live(&self) -> Option<(String, u64, u64, String)> {
        let state = self.state.lock().expect("progress state lock is not poisoned");
        state.callback.as_ref().map(|callback| {
            let (total, completed, message) = callback();
            (state.phase.clone(), total, completed, message)
        })
    }

    fn done_calls(&self) -> usize {
        self.done_calls.load(Ordering::Relaxed)
    }
}

impl Progress for RecordingProgress {
    fn set_phase(&self, phase: &str) {
        let mut state = self.state.lock().expect("progress state lock is not poisoned");
        if let Some(callback) = &state.callback {
            let (total, completed, message) = callback();
            let phase = state.phase.clone();
            state.snapshots.push((phase, total, completed, message));
        }
        phase.clone_into(&mut state.phase);
        state.callback = None;
    }

    fn set_determinate(&self, callback: Box<dyn Fn() -> (u64, u64, String) + Send + Sync + 'static>) {
        let callback: ProgressCallback = Arc::from(callback);
        let mut state = self.state.lock().expect("progress state lock is not poisoned");
        let (total, completed, message) = callback();
        let phase = state.phase.clone();
        state.snapshots.push((phase, total, completed, message));
        state.callback = Some(callback);
    }

    fn set_indeterminate(&self, _callback: Box<dyn Fn() -> String + Send + Sync + 'static>) {}
    fn println(&self, _message: &str) {}

    fn done(&self) {
        let mut state = self.state.lock().expect("progress state lock is not poisoned");
        if let Some(callback) = &state.callback {
            let (total, completed, message) = callback();
            let phase = state.phase.clone();
            state.snapshots.push((phase, total, completed, message));
        }
        self.done_calls.fetch_add(1, Ordering::Relaxed);
    }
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
        Some(Duration::from_secs(10)),
        Arc::new(BugLabelMatcher::default()),
        NoOpProgress,
    );
    let references = [CrateRef::new("serde", None)];
    let facts = collector.collect(&references, false).await.unwrap().next().unwrap();

    assert_eq!(facts.crate_spec.version().to_string(), "1.0.228");
    assert!(facts.crates_data.is_found());
    assert!(facts.code_data.is_found());
    assert!(facts.git_data.is_found());
    assert!(facts.hosting_data.is_found());
    assert!(facts.coverage_data.is_found());
    assert!(facts.docs_data.is_found());
}

#[tokio::test]
async fn collector_waits_indefinitely_when_wait_timeout_is_none() {
    let server = MockServer::start().await;
    mount_catalog_fixtures(&server).await;
    mount_ready_dynamic_fixtures(&server, false).await;
    Mock::given(method("GET"))
        .and(path_matcher("/v1/crates/serde/1.0.228/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(1)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_ready_code_fixture(&server).await;

    let collector = Collector::new(
        url::Url::parse(&server.uri()).unwrap(),
        None,
        Arc::new(BugLabelMatcher::default()),
        NoOpProgress,
    );

    let references = [CrateRef::new("serde", None)];
    let facts = collector
        .collect(&references, false)
        .await
        .expect("pending data resolves without an overall deadline");
    assert!(facts.into_iter().all(|facts| facts.code_data.is_found()));
}

#[tokio::test]
async fn collector_fails_fast_when_another_code_request_is_pending() {
    let server = MockServer::start().await;
    for name in ["failing-crate", "pending-crate"] {
        mount_catalog_without_repository(&server, name).await;
        mount(
            &server,
            format!("/v1/crates/{name}/1.0.0/docs"),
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
    }
    Mock::given(method("GET"))
        .and(path_matcher("/v1/crates/failing-crate/1.0.0/code"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_matcher("/v1/crates/pending-crate/1.0.0/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(60)))
        .mount(&server)
        .await;

    let collector = Collector::new(
        url::Url::parse(&server.uri()).unwrap(),
        None,
        Arc::new(BugLabelMatcher::default()),
        NoOpProgress,
    );
    let references = [CrateRef::new("failing-crate", None), CrateRef::new("pending-crate", None)];

    let result = tokio::time::timeout(Duration::from_secs(2), collector.collect(&references, false))
        .await
        .expect("a sibling failure cancels the indefinitely pending request");
    assert!(result.is_err());
}

#[tokio::test]
async fn collector_times_out_when_wait_timeout_is_exceeded() {
    let server = MockServer::start().await;
    mount_catalog_fixtures(&server).await;
    mount_ready_dynamic_fixtures(&server, false).await;
    Mock::given(method("GET"))
        .and(path_matcher("/v1/crates/serde/1.0.228/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(30)))
        .mount(&server)
        .await;
    mount_ready_code_fixture(&server).await;

    let collector = Collector::new(
        url::Url::parse(&server.uri()).unwrap(),
        Some(Duration::from_secs(2)),
        Arc::new(BugLabelMatcher::default()),
        NoOpProgress,
    );

    let references = [CrateRef::new("serde", None)];
    let Err(error) = collector.collect(&references, false).await else {
        panic!("the pending response exceeds the overall deadline");
    };
    assert!(
        error
            .to_string()
            .contains("Fact Service retrieval timed out after 2 seconds while waiting for pending data")
    );
}

#[tokio::test]
async fn collector_reports_two_stage_determinate_progress() {
    let server = MockServer::start().await;
    mount_catalog_fixtures(&server).await;
    mount_ready_dynamic_fixtures(&server, false).await;
    Mock::given(method("GET"))
        .and(path_matcher("/v1/crates/serde/1.0.228/code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(StatusEnvelope::<CodePayload>::pending(1)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_ready_code_fixture(&server).await;
    let progress = RecordingProgress::new();
    let collector = Collector::new(
        url::Url::parse(&server.uri()).unwrap(),
        None,
        Arc::new(BugLabelMatcher::default()),
        progress.clone(),
    );

    let collection = tokio::spawn(async move {
        let references = [CrateRef::new("serde", None)];
        collector.collect(&references, false).await.map(Iterator::collect::<Vec<_>>)
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((phase, _, _, message)) = progress.live()
                && phase == "Collecting"
                && message.contains("waiting for analysis")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the pending response remains observable in progress");
    let facts = collection.await.expect("collection task completes").expect("collection succeeds");

    assert_eq!(facts.len(), 1);
    assert_eq!(
        progress.latest("Catalog"),
        Some((2, 2, "loading catalog facts for 1 package (2/2 resources)".to_owned()))
    );
    let (total, completed, message) = progress.latest("Collecting").expect("Collecting progress is recorded");
    assert_eq!(total, 5);
    assert_eq!(completed, 5);
    assert_eq!(message, "loading dynamic facts for 1 package (5/5 resources)");
    assert_eq!(progress.done_calls(), 1);

    let error_progress = RecordingProgress::new();
    let error_server = MockServer::start().await;
    let error_collector = Collector::new(
        url::Url::parse(&error_server.uri()).unwrap(),
        None,
        Arc::new(BugLabelMatcher::default()),
        error_progress.clone(),
    );
    assert!(error_collector.collect(&[CrateRef::new("missing", None)], false).await.is_err());
    assert_eq!(error_progress.done_calls(), 1);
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

/// Mounts a crate and version Catalog pair without a repository resource.
async fn mount_catalog_without_repository(server: &MockServer, name: &str) {
    mount(
        server,
        format!("/v1/crates/{name}"),
        StatusEnvelope::ready(CrateCatalogPayload {
            name: name.to_owned(),
            created_at: 1,
            updated_at: 2,
            repository: None,
            categories: Vec::new(),
            keywords: Vec::new(),
            owners: Vec::new(),
            monthly_downloads: Vec::new(),
            downloads: 1_000,
            dependents: 20,
            versions_last_90_days: 1,
            versions_last_180_days: 2,
            versions_last_365_days: 3,
            total_advisories: AdvisoryCountsPayload::default(),
            latest_version: "1.0.0".to_owned(),
            catalog_updated_at: 3,
        }),
    )
    .await;
    mount(
        server,
        format!("/v1/crates/{name}/1.0.0"),
        StatusEnvelope::ready(VersionCatalogPayload {
            name: name.to_owned(),
            version: "1.0.0".to_owned(),
            description: "Test crate".to_owned(),
            homepage: None,
            documentation: None,
            license: "MIT".to_owned(),
            rust_version: "1.56".to_owned(),
            edition: Some("2021".to_owned()),
            features: BTreeMap::default(),
            created_at: 4,
            updated_at: 5,
            yanked: false,
            downloads: 500,
            monthly_downloads: Vec::new(),
            advisories: AdvisoryCountsPayload::default(),
            repo_spec: None,
        }),
    )
    .await;
}

async fn mount_ready_dynamic_fixtures(server: &MockServer, include_code: bool) {
    if include_code {
        mount_ready_code_fixture(server).await;
    }
    mount(
        server,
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
        server,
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
        server,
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
        server,
        "/v1/repos/github.com/serde-rs/serde/coverage",
        StatusEnvelope::ready(CoveragePayload {
            code_coverage_percentage: 95.0,
        }),
    )
    .await;
}

async fn mount_ready_code_fixture(server: &MockServer) {
    mount(
        server,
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
}

async fn mount<T: serde::Serialize>(server: &MockServer, path: impl Into<String>, envelope: StatusEnvelope<T>) {
    Mock::given(method("GET"))
        .and(path_matcher(path))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope))
        .mount(server)
        .await;
}
