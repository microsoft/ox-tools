// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::num::NonZeroUsize;
use std::net::Ipv4Addr;
use std::process::Command;
use std::sync::Arc;

use cargo_aprz_backend::storage::{ClaimOutcome, JobMessage};
use cargo_aprz_backend::workers::Dispatcher;
use cargo_aprz_backend::workers::providers::{FixedRepoCloneUrlResolver, ProviderConfig};
use cargo_aprz_backend::{api_router, capture_logs_with};
use fetch::HttpClient;
use fetch::tokio::TokioDeps;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;

use common::{ACCOUNT, Azurite, KEY};

const NOW: i64 = 1_800_000_000;
const REPO_URL: &str = "https://github.com/owner/fixture";

#[test]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
fn binary_refresh_sweep_writes_structured_stdout_telemetry() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-aprz-backend"))
        .args([
            "run-refresh-sweep",
            "--storage-account",
            ACCOUNT,
            "--storage-container",
            azurite.names().container(),
        ])
        .arg("--storage-blob-endpoint")
        .arg(azurite.endpoints.blob("").as_str())
        .arg("--storage-table-endpoint")
        .arg(azurite.endpoints.table("").as_str())
        .arg("--storage-queue-endpoint")
        .arg(azurite.endpoints.queue("").as_str())
        .args(["--storage-key", KEY])
        .output()
        .expect("backend binary runs");

    assert!(
        output.status.success(),
        "backend failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("backend stdout is UTF-8");
    assert!(stdout.contains("run-refresh-sweep started"), "{stdout}");
    assert!(stdout.contains("run-refresh-sweep finished"), "{stdout}");
}

#[test]
#[cfg_attr(miri, ignore = "Azurite and Wiremock subprocess integration is unsupported by Miri")]
fn api_and_worker_requests_emit_structured_telemetry() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime builds");
    let ((), output) = capture_logs_with(|| {
        runtime.block_on(async {
            let Some(azurite) = Azurite::start() else {
                return;
            };
            _ = (azurite.blob(), azurite.table(), azurite.queue());
            let store = azurite.store();
            store.ensure_schema().await.expect("schema exists");
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/v2/github/owner/repos/fixture"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "totals": {"coverage": 73.5}
                })))
                .mount(&server)
                .await;

            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("API port binds");
            let address = listener.local_addr().expect("API address");
            let router = api_router(store.clone()).await.expect("API router builds");
            let api = tokio::spawn(async move {
                axum::serve(listener, router).await.expect("API serves");
            });
            let client = HttpClient::builder_tokio(TokioDeps::default())
                .tls_options(fetch::tls::TlsOptions::new_rustls())
                .insecure_allow_http()
                .build();
            let response = client
                .get(format!("http://{address}/v1/crates/missing"))
                .fetch()
                .await
                .expect("API request succeeds");
            assert_eq!(response.status(), fetch::StatusCode::OK);
            api.abort();
            let _ = api.await;

            let base = url::Url::parse(&server.uri()).expect("Wiremock URL parses");
            let temporary = tempfile::tempdir().expect("resolver fixture directory exists");
            let resolver_url = url::Url::from_file_path(temporary.path()).expect("resolver fixture URL parses");
            let dispatcher = Dispatcher::new(
                store.clone(),
                ProviderConfig {
                    crates_download_base_url: base.clone(),
                    docs_rs_base_url: base.clone(),
                    github_base_url: base.clone(),
                    codeberg_base_url: base.clone(),
                    codecov_base_url: base,
                    repo_clone_url_resolver: Arc::new(FixedRepoCloneUrlResolver::new(resolver_url)),
                },
                Vec::new(),
                NonZeroUsize::new(1).expect("worker concurrency is non-zero"),
                1,
                100,
            );
            let job = JobMessage {
                job_kind: "coverage".to_owned(),
                target_key: REPO_URL.to_owned(),
                enqueued_at: NOW,
                correlation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            };
            let token = blake3::hash(format!("coverage:{REPO_URL}:{NOW}").as_bytes()).to_hex().to_string();
            assert_eq!(
                store
                    .try_acquire_claim("coverage", REPO_URL, NOW, 3_600, &token)
                    .await
                    .expect("claim acquires"),
                ClaimOutcome::Acquired { created_at: NOW }
            );
            store.enqueue_ondemand(&job).await.expect("worker job enqueues");
            dispatcher.process_once(NOW).await.expect("worker job completes");
        });
    });

    for expected in [
        "api request",
        "path=/v1/crates/{name}",
        "http_status=200",
        "artifact_status=unavailable",
        "duration_ms=",
        "operation=worker job started",
        "operation=worker job completed",
        "job_kind=coverage",
        "target_key=",
        "outcome=completed",
        "correlation_id=",
        "upstream_service=codecov",
    ] {
        assert!(output.contains(expected), "missing {expected:?} in:\n{output}");
    }
}
