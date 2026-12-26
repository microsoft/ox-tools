// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZeroUsize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use cargo_aprz_backend::storage::{ClaimOutcome, FactStore, JobMessage};
use cargo_aprz_backend::workers::Dispatcher;
use cargo_aprz_backend::workers::providers::{FixedRepoCloneUrlResolver, ProviderConfig};
use cargo_aprz_protocol::{
    ArtifactEnvelope, ArtifactKind, CodePayload, CoveragePayload, DocsPayload, GitPayload, HostingPayload, RepoSpec, artifact_blob_path,
};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;

use common::Azurite;

const NOW: i64 = 1_800_000_000;
const CRATE: &str = "fixture";
const VERSION: &str = "1.2.3";
const REPO_URL: &str = "https://github.com/owner/fixture";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn all_five_jobs_reach_ready_artifacts_and_release_storage_state() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    _ = azurite.blob();
    _ = azurite.table();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let repository = bare_repository();
    let server = provider_server().await;
    let dispatcher = dispatcher(&store, &server, &repository, 3, 1, 100);

    for kind in ["code", "docs", "git", "hosting", "coverage"] {
        enqueue_claimed(&store, false, kind, target(kind)).await;
    }
    for _ in 0..5 {
        dispatcher.process_once(NOW).await.expect("bounded pass succeeds");
    }

    let code: CodePayload = ready(&store, code_path(ArtifactKind::Code)).await;
    assert!(code.source_files_analyzed > 0);
    assert_eq!(code.example_count, 1);
    let docs: DocsPayload = ready(&store, code_path(ArtifactKind::Docs)).await;
    assert_eq!(docs.public_api_elements, 2);
    let git: GitPayload = ready(&store, repo_path(ArtifactKind::Git)).await;
    assert_eq!(git.commit_count, 2);
    assert!(git.workflows_detected && git.miri_detected && git.clippy_detected);
    let hosting: HostingPayload = ready(&store, repo_path(ArtifactKind::Hosting)).await;
    assert_eq!(hosting.stars, 17);
    assert_eq!((hosting.issues.len(), hosting.pull_requests.len()), (1, 1));
    let coverage: CoveragePayload = ready(&store, repo_path(ArtifactKind::Coverage)).await;
    assert_eq!(coverage.code_coverage_percentage, 73.5);

    for kind in ["code", "docs", "git", "hosting", "coverage"] {
        assert_claim_released(&store, kind).await;
    }
    assert_eq!(
        azurite
            .queue()
            .dequeue(azurite.names().ondemand_queue(), 1, 30)
            .await
            .expect("queue reads")
            .len(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn cold_miss_failure_writes_one_hour_unavailable() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let repository = fixed_repo();
    let dispatcher = dispatcher(&store, &server, &repository, 2, 1, 100);
    enqueue_claimed(&store, false, "coverage", REPO_URL).await;

    dispatcher.process_once(NOW).await.expect("job completes");

    let artifact: ArtifactEnvelope<CoveragePayload> = store
        .read_artifact(&repo_path(ArtifactKind::Coverage))
        .await
        .expect("artifact reads")
        .expect("artifact exists");
    assert!(matches!(
        artifact,
        ArtifactEnvelope::Unavailable {
            collected_at: NOW,
            expires_at,
            ..
        } if expires_at == NOW + 3600
    ));
    assert_claim_released(&store, "coverage").await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn refresh_failure_preserves_existing_ready_blob() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let path = repo_path(ArtifactKind::Coverage);
    let previous = ArtifactEnvelope::ready(
        NOW - 10,
        CoveragePayload {
            code_coverage_percentage: 91.0,
        },
    );
    store.write_artifact(&path, &previous).await.expect("ready seed");
    let repository = fixed_repo();
    let dispatcher = dispatcher(&store, &server, &repository, 2, 1, 100);
    enqueue_claimed(&store, true, "coverage", REPO_URL).await;

    dispatcher.process_once(NOW).await.expect("refresh completes");

    assert_eq!(
        store.read_artifact::<CoveragePayload>(&path).await.expect("artifact reads"),
        Some(previous)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn ready_code_and_docs_are_immutable_and_skip_upstream() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let server = MockServer::start().await;
    let repository = fixed_repo();
    let dispatcher = dispatcher(&store, &server, &repository, 3, 1, 100);
    let code = ArtifactEnvelope::ready(
        NOW - 10,
        CodePayload {
            source_files_analyzed: 1,
            source_files_with_errors: 0,
            production_lines: 1,
            test_lines: 0,
            comment_lines: 0,
            unsafe_count: 0,
            example_count: 0,
        },
    );
    let docs = ArtifactEnvelope::ready(
        NOW - 10,
        DocsPayload {
            doc_coverage_percentage: 100.0,
            public_api_elements: 1,
            undocumented_elements: 0,
            examples_in_docs: 0,
            has_crate_level_docs: true,
            broken_doc_links: 0,
        },
    );
    store
        .write_artifact(&code_path(ArtifactKind::Code), &code)
        .await
        .expect("code seed");
    store
        .write_artifact(&code_path(ArtifactKind::Docs), &docs)
        .await
        .expect("docs seed");
    enqueue_claimed(&store, false, "code", target("code")).await;
    enqueue_claimed(&store, false, "docs", target("docs")).await;

    for _ in 0..2 {
        dispatcher.process_once(NOW).await.expect("immutable jobs complete");
    }

    assert_eq!(
        store
            .read_artifact::<CodePayload>(&code_path(ArtifactKind::Code))
            .await
            .expect("code reads"),
        Some(code)
    );
    assert_eq!(
        store
            .read_artifact::<DocsPayload>(&code_path(ArtifactKind::Docs))
            .await
            .expect("docs reads"),
        Some(docs)
    );
    assert!(server.received_requests().await.expect("request log").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn quota_pause_only_stops_hosting_refresh() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let repository = bare_repository();
    let coverage_server = provider_server().await;
    let dispatcher = dispatcher(&store, &coverage_server, &repository, 3, 1, 100);
    store.update_github_quota(0, NOW + 1000).await.expect("quota seed");
    for kind in ["hosting", "git", "coverage"] {
        enqueue_claimed(&store, true, kind, REPO_URL).await;
    }

    dispatcher.process_once(NOW).await.expect("first refresh pass");
    dispatcher.process_once(NOW).await.expect("second refresh pass");

    assert!(
        store
            .read_artifact::<GitPayload>(&repo_path(ArtifactKind::Git))
            .await
            .expect("git artifact reads")
            .is_some()
    );
    assert!(
        store
            .read_artifact::<CoveragePayload>(&repo_path(ArtifactKind::Coverage))
            .await
            .expect("coverage artifact reads")
            .is_some()
    );
    assert!(
        store
            .read_artifact::<HostingPayload>(&repo_path(ArtifactKind::Hosting))
            .await
            .expect("hosting artifact reads")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn github_rate_limits_defer_jobs_without_unavailable_artifacts() {
    for (status, use_retry_after) in [(429, true), (403, false)] {
        let Some(azurite) = Azurite::start() else {
            return;
        };
        let store = azurite.store();
        store.ensure_schema().await.expect("schema exists");
        let server = MockServer::start().await;
        let response = if use_retry_after {
            ResponseTemplate::new(status).insert_header("retry-after", "60")
        } else {
            let reset_at = jiff::Timestamp::now().as_second() + 60;
            ResponseTemplate::new(status)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset_at.to_string())
        };
        Mock::given(method("GET"))
            .and(path("/repos/owner/fixture"))
            .respond_with(response)
            .mount(&server)
            .await;
        let repository = bare_repository();
        let dispatcher = dispatcher(&store, &server, &repository, 2, 1, 100);
        enqueue_claimed(&store, false, "hosting", REPO_URL).await;

        let report = dispatcher.process_once(NOW).await.expect("rate limit defers job");

        assert!(
            store
                .read_artifact::<HostingPayload>(&repo_path(ArtifactKind::Hosting))
                .await
                .expect("hosting artifact reads")
                .is_none()
        );
        assert_eq!(
            store
                .try_acquire_claim("hosting", REPO_URL, NOW + 1, 10, "deferred-job-check")
                .await
                .expect("deferred claim is checked"),
            ClaimOutcome::Rejected { created_at: NOW }
        );
        assert_eq!(
            report,
            cargo_aprz_backend::workers::ProcessReport { processed: 1, paused: 1 },
            "HTTP {status} should pause the job"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn codeberg_refresh_hosting_job_compacts_forge_native_records() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    store.update_github_quota(0, NOW + 1000).await.expect("quota seed");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "stars_count": 9,
            "forks_count": 2,
            "watchers_count": 7
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture/issues"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "created_at": "2026-01-01T00:00:00Z",
                "closed_at": null,
                "state": "open",
                "labels": [{"name": "kind/bug"}]
            }
        ])))
        .mount(&server)
        .await;
    let repository = fixed_repo();
    let dispatcher = dispatcher(&store, &server, &repository, 2, 1, 100);
    let target = "https://codeberg.org/owner/fixture";
    enqueue_claimed(&store, true, "hosting", target).await;

    dispatcher.process_once(NOW).await.expect("Codeberg job completes");

    let repo = RepoSpec::parse(&url::Url::parse(target).expect("Codeberg URL")).expect("repo spec");
    let path = artifact_blob_path(ArtifactKind::Hosting, "", "", Some(&repo)).expect("Codeberg artifact path");
    let payload: HostingPayload = ready(&store, path).await;
    assert_eq!((payload.stars, payload.forks, payload.subscribers), (9, 2, 7));
    assert_eq!(payload.label_table, ["kind/bug"]);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn codeberg_hosting_job_follows_link_pagination_with_custom_page_size() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "stars_count": 9,
            "forks_count": 2,
            "watchers_count": 7
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture/issues"))
        .and(query_param("limit", "100"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        "<{}/repos/owner/fixture/issues/page2?state=all&limit=100>; rel=\"next\"",
                        server.uri()
                    ),
                )
                .set_body_json(serde_json::json!([{
                    "created_at": "2026-01-01T00:00:00Z",
                    "closed_at": null,
                    "state": "open",
                    "labels": [{"name": "first"}]
                }])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture/issues/page2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{
            "created_at": "2026-01-02T00:00:00Z",
            "closed_at": null,
            "state": "open",
            "labels": [{"name": "second"}]
        }])))
        .mount(&server)
        .await;
    let repository = fixed_repo();
    let dispatcher = dispatcher(&store, &server, &repository, 2, 1, 100);
    let target = "https://codeberg.org/owner/fixture";
    enqueue_claimed(&store, false, "hosting", target).await;

    dispatcher.process_once(NOW).await.expect("Codeberg pagination job completes");

    let repo = RepoSpec::parse(&url::Url::parse(target).expect("Codeberg URL")).expect("repo spec");
    let path = artifact_blob_path(ArtifactKind::Hosting, "", "", Some(&repo)).expect("Codeberg artifact path");
    let payload: HostingPayload = ready(&store, path).await;
    assert_eq!(payload.label_table, ["first", "second"]);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn malformed_message_is_poisoned_verbatim_and_deleted() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let server = MockServer::start().await;
    let repository = fixed_repo();
    let dispatcher = dispatcher(&store, &server, &repository, 2, 1, 100);
    let malformed = "{\"job_kind\":";
    azurite
        .queue()
        .enqueue(azurite.names().ondemand_queue(), malformed, None)
        .await
        .expect("malformed job enqueues");

    let report = dispatcher.process_once(NOW).await.expect("poison pass");
    assert_eq!(report.processed, 1);
    let poison = azurite
        .queue()
        .dequeue(azurite.names().poison_queue(), 1, 30)
        .await
        .expect("poison reads")
        .pop()
        .expect("poison message");
    assert_eq!(poison.message_text, malformed);
    assert_eq!(
        azurite
            .queue()
            .dequeue(azurite.names().ondemand_queue(), 1, 1)
            .await
            .expect("source reads")
            .len(),
        0
    );
}

fn dispatcher(
    store: &FactStore,
    server: &MockServer,
    repository: &UrlPath,
    concurrency: usize,
    reserve: usize,
    quota_reserve: i64,
) -> Dispatcher {
    let base = url::Url::parse(&server.uri()).expect("Wiremock URL");
    let config = ProviderConfig {
        crates_download_base_url: base.clone(),
        docs_rs_base_url: base.clone(),
        github_base_url: base.clone(),
        codeberg_base_url: base.clone(),
        codecov_base_url: base,
        repo_clone_url_resolver: std::sync::Arc::new(FixedRepoCloneUrlResolver::new(
            url::Url::from_file_path(&repository.path).expect("bare repository URL"),
        )),
    };
    Dispatcher::new(
        store.clone(),
        config,
        Vec::new(),
        NonZeroUsize::new(concurrency).expect("non-zero concurrency"),
        reserve,
        quota_reserve,
    )
}

async fn provider_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/fixture/fixture-1.2.3.crate"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(crate_archive()))
        .mount(&server)
        .await;
    let docs = serde_json::to_vec(&rustdoc_json()).expect("rustdoc JSON fixture");
    Mock::given(method("GET"))
        .and(path("/crate/fixture/1.2.3/json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(zstd::stream::encode_all(docs.as_slice(), 3).expect("rustdoc fixture compresses")),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "stargazers_count": 17,
                    "forks_count": 4,
                    "subscribers_count": 3
                }))
                .insert_header("x-ratelimit-remaining", "4500")
                .insert_header("x-ratelimit-reset", (NOW + 1000).to_string()),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/fixture/issues"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "created_at": "2026-01-01T00:00:00Z",
                "closed_at": null,
                "state": "open",
                "labels": [{"name": "bug"}]
            },
            {
                "created_at": "2026-01-02T00:00:00Z",
                "closed_at": "2026-01-03T00:00:00Z",
                "state": "closed",
                "pull_request": {"merged_at": "2026-01-03T00:00:00Z"},
                "labels": []
            }
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/github/owner/repos/fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"totals": {"coverage": 73.5}})))
        .mount(&server)
        .await;
    server
}

async fn enqueue_claimed(store: &FactStore, refresh: bool, kind: &str, target_key: &str) {
    let input = if refresh {
        format!("refresh:{kind}:{target_key}:{NOW}")
    } else {
        format!("{kind}:{target_key}:{NOW}")
    };
    let token = blake3::hash(input.as_bytes()).to_hex().to_string();
    assert_eq!(
        store
            .try_acquire_claim(kind, target_key, NOW, 3600, &token)
            .await
            .expect("claim acquires"),
        ClaimOutcome::Acquired { created_at: NOW }
    );
    let job = JobMessage {
        job_kind: kind.to_owned(),
        target_key: target_key.to_owned(),
        enqueued_at: NOW,
        correlation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
    };
    if refresh {
        store.enqueue_refresh(&job).await.expect("refresh enqueues");
    } else {
        store.enqueue_ondemand(&job).await.expect("ondemand enqueues");
    }
}

async fn assert_claim_released(store: &FactStore, kind: &str) {
    assert_eq!(
        store
            .try_acquire_claim(kind, target(kind), NOW + 1, 10, "verification")
            .await
            .expect("released claim is checked"),
        ClaimOutcome::Acquired { created_at: NOW + 1 }
    );
}

fn target(kind: &str) -> &'static str {
    if matches!(kind, "code" | "docs") {
        "fixture@1.2.3"
    } else {
        REPO_URL
    }
}

fn code_path(kind: ArtifactKind) -> String {
    artifact_blob_path(kind, CRATE, VERSION, None).expect("crate artifact path")
}

fn repo_path(kind: ArtifactKind) -> String {
    let repo = RepoSpec::parse(&url::Url::parse(REPO_URL).expect("repo URL")).expect("repo spec");
    artifact_blob_path(kind, "", "", Some(&repo)).expect("repo artifact path")
}

async fn ready<T>(store: &FactStore, path: String) -> T
where
    T: serde::de::DeserializeOwned,
{
    let artifact = store
        .read_artifact::<T>(&path)
        .await
        .expect("artifact reads")
        .expect("artifact exists");
    match artifact {
        ArtifactEnvelope::Ready { data, .. } => data,
        ArtifactEnvelope::Unavailable { .. } => panic!("expected ready artifact at {path}"),
    }
}

fn crate_archive() -> Vec<u8> {
    let buffer = Vec::new();
    let encoder = flate2::write::GzEncoder::new(buffer, flate2::Compression::fast());
    let mut archive = tar::Builder::new(encoder);
    add_tar_file(&mut archive, "fixture-1.2.3/Cargo.toml", b"[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2021\"\n\n[[example]]\nname = \"demo\"\npath = \"examples/demo.rs\"\n");
    add_tar_file(
        &mut archive,
        "fixture-1.2.3/src/lib.rs",
        b"/// Value.\npub fn value() -> u32 { 1 }\n\n#[test]\nfn unit() { assert_eq!(value(), 1); }\n",
    );
    add_tar_file(&mut archive, "fixture-1.2.3/examples/demo.rs", b"fn main() {}\n");
    archive.into_inner().expect("tar finishes").finish().expect("gzip finishes")
}

fn add_tar_file<W: Write>(archive: &mut tar::Builder<W>, path: &str, bytes: &[u8]) {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    archive.append_data(&mut header, path, bytes).expect("tar fixture entry");
}

fn rustdoc_json() -> serde_json::Value {
    serde_json::json!({
        "format_version": 57,
        "root": 0,
        "crate_version": "1.2.3",
        "includes_private": false,
        "index": {
            "0": {
                "id": 0,
                "crate_id": 0,
                "name": "fixture",
                "span": null,
                "visibility": "public",
                "docs": "Fixture crate.\n\n```rust\nvalue();\n```",
                "links": {},
                "attrs": [],
                "deprecation": null,
                "inner": {"module": {"is_crate": true, "items": [1], "is_stripped": false}}
            },
            "1": {
                "id": 1,
                "crate_id": 0,
                "name": "value",
                "span": null,
                "visibility": "public",
                "docs": "Returns a value.",
                "links": {},
                "attrs": [],
                "deprecation": null,
                "inner": {
                    "struct": {
                        "kind": {"plain": {"fields": [], "has_stripped_fields": false}},
                        "generics": {"params": [], "where_predicates": []},
                        "impls": []
                    }
                }
            }
        },
        "paths": {
            "0": {"crate_id": 0, "path": ["fixture"], "kind": "module"}
        },
        "external_crates": {},
        "target": {"triple": "x86_64-unknown-linux-gnu", "target_features": []}
    })
}

#[derive(Clone)]
struct UrlPath {
    path: PathBuf,
    _root: Arc<tempfile::TempDir>,
}

fn fixed_repo() -> UrlPath {
    let root = Arc::new(tempfile::tempdir().expect("temporary repository placeholder"));
    UrlPath {
        path: root.path().to_owned(),
        _root: root,
    }
}

fn bare_repository() -> UrlPath {
    let root = tempfile::tempdir_in(std::env::temp_dir()).expect("Git test root");
    let work = root.path().join("work");
    std::fs::create_dir_all(work.join(".github/workflows")).expect("workflow directory");
    std::fs::write(
        work.join(".github/workflows/ci.yml"),
        "steps:\n  - run: cargo miri test\n  - run: cargo clippy\n",
    )
    .expect("workflow fixture");
    std::fs::write(work.join("README.md"), "fixture\n").expect("README fixture");
    run_git(&work, &["init", "-b", "main"]);
    git_commit(&work, "first", "2025-01-01T00:00:00Z");
    std::fs::write(work.join("README.md"), "fixture update\n").expect("README update");
    git_commit(&work, "second", "2026-01-01T00:00:00Z");
    let bare = root.path().join("fixture.git");
    run_git(
        root.path(),
        &[
            "clone",
            "--bare",
            work.to_str().expect("UTF-8 Git work path"),
            bare.to_str().expect("UTF-8 bare path"),
        ],
    );
    UrlPath {
        path: bare,
        _root: Arc::new(root),
    }
}

fn git_commit(work: &Path, message: &str, date: &str) {
    run_git(work, &["add", "."]);
    let output = Command::new("git")
        .args(["commit", "-m", message])
        .current_dir(work)
        .env("GIT_AUTHOR_NAME", "Worker Test")
        .env("GIT_AUTHOR_EMAIL", "worker@example.test")
        .env("GIT_COMMITTER_NAME", "Worker Test")
        .env("GIT_COMMITTER_EMAIL", "worker@example.test")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .expect("git commit");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn run_git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("git command");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}
