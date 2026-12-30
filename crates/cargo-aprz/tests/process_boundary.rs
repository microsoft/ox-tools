// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![cfg(not(miri))]

use std::net::{Ipv4Addr, TcpListener};
use std::process::Command;

use cargo_aprz_protocol::{
    AdvisoryCountsPayload, CodePayload, CoveragePayload, CrateCatalogPayload, DocsPayload, GitPayload, HostingPayload, OwnerPayload,
    OwnerPayloadKind, RepoSpec, StatusEnvelope, VersionCatalogPayload,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
#[gamma::resource("cargo-aprz-cargo-subprocess")]
mod cargo_subprocess_resource {}

fn cargo_aprz() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cargo-aprz"))
}

#[test]
fn binary_delegates_to_the_command_dispatcher() {
    let output = cargo_aprz()
        .args(["aprz", "--help"])
        .output()
        .expect("the built cargo-aprz binary must be executable");

    assert!(output.status.success(), "stderr:\n{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Appraise the quality of Rust dependencies"),
        "stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn binary_exits_nonzero_when_command_execution_fails() {
    let output = cargo_aprz()
        .args(["aprz", "validate", "--manifest-path", "this-manifest-does-not-exist/Cargo.toml"])
        .output()
        .expect("the built cargo-aprz binary must be executable");

    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("ERROR:"), "{output:?}");
}

#[tokio::test]
async fn cli_reports_ready_facts_to_console_and_json() {
    let server = ready_server().await;
    let console = cargo_aprz()
        .args([
            "aprz",
            "crates",
            "serde@1.0.228",
            "--backend-url",
            &server.uri(),
            "--wait-timeout",
            "10s",
            "--color",
            "never",
            "--console",
        ])
        .output()
        .expect("the CLI process starts");
    assert!(console.status.success(), "stderr:\n{}", String::from_utf8_lossy(&console.stderr));
    let stdout = String::from_utf8_lossy(&console.stdout);
    assert!(stdout.contains("serde"), "{stdout}");
    assert!(stdout.contains("1.0.228"), "{stdout}");
    assert!(stdout.contains("usage.total_downloads"), "{stdout}");
    assert!(stdout.contains("trust.code_coverage_percentage"), "{stdout}");

    let directory = tempfile::tempdir().expect("report directory");
    let report = directory.path().join("report.json");
    let json = cargo_aprz()
        .args([
            "aprz",
            "crates",
            "serde@1.0.228",
            "--backend-url",
            &server.uri(),
            "--wait-timeout",
            "10s",
            "--json",
            report.to_str().expect("temporary report path is UTF-8"),
        ])
        .output()
        .expect("the CLI process starts");
    assert!(json.status.success(), "stderr:\n{}", String::from_utf8_lossy(&json.stderr));
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(report).expect("JSON report exists")).expect("valid JSON report");
    assert_eq!(report["crates"][0]["name"], "serde");
    assert_eq!(report["crates"][0]["version"], "1.0.228");
    assert_eq!(report["crates"][0]["metrics"]["trust.code_coverage_percentage"], 91.0);
}

#[tokio::test]
async fn cli_treats_unavailable_fact_groups_as_fail_open() {
    let server = unavailable_server().await;
    let output = cargo_aprz()
        .args([
            "aprz",
            "crates",
            "serde@1.0.228",
            "--backend-url",
            &server.uri(),
            "--wait-timeout",
            "10s",
            "--console",
            "--error-if-high-risk",
        ])
        .output()
        .expect("the CLI process starts");
    assert!(output.status.success(), "stderr:\n{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn cli_fails_when_backend_is_unreachable() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("unused port is reserved");
    let port = listener.local_addr().expect("unused port address").port();
    drop(listener);
    let backend_url = format!("http://127.0.0.1:{port}");
    let output = cargo_aprz()
        .args(["aprz", "crates", "serde", "--backend-url", &backend_url, "--wait-timeout", "1s"])
        .output()
        .expect("the CLI process starts");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requesting Fact Service URL") || stderr.contains("Fact Service retrieval timed out"),
        "stderr:\n{stderr}"
    );
}

async fn ready_server() -> MockServer {
    let server = server_with_catalog().await;
    mount(&server, "/v1/crates/serde/1.0.228/code", StatusEnvelope::ready(code_payload())).await;
    mount(
        &server,
        "/v1/crates/serde/1.0.228/docs",
        StatusEnvelope::ready(DocsPayload {
            doc_coverage_percentage: 100.0,
            public_api_elements: 20,
            undocumented_elements: 0,
            examples_in_docs: 5,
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
            last_commit_at: 10,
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
            stars: 30_000,
            forks: 2_500,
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
            code_coverage_percentage: 91.0,
        }),
    )
    .await;
    server
}

async fn unavailable_server() -> MockServer {
    let server = server_with_catalog().await;
    for endpoint in [
        "/v1/crates/serde/1.0.228/code",
        "/v1/crates/serde/1.0.228/docs",
        "/v1/repos/github.com/serde-rs/serde/git",
        "/v1/repos/github.com/serde-rs/serde/hosting",
        "/v1/repos/github.com/serde-rs/serde/coverage",
    ] {
        mount(&server, endpoint, StatusEnvelope::<()>::unavailable()).await;
    }
    server
}

async fn server_with_catalog() -> MockServer {
    let server = MockServer::start().await;
    mount(
        &server,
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
            downloads: 1_000_000,
            dependents: 100,
            versions_last_90_days: 1,
            versions_last_180_days: 2,
            versions_last_365_days: 3,
            total_advisories: AdvisoryCountsPayload::default(),
            latest_version: "1.0.228".to_owned(),
            catalog_updated_at: 2,
        }),
    )
    .await;
    mount(
        &server,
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
            features: std::collections::BTreeMap::default(),
            created_at: 1,
            updated_at: 2,
            yanked: false,
            downloads: 500_000,
            monthly_downloads: Vec::new(),
            advisories: AdvisoryCountsPayload::default(),
            repo_spec: Some(
                RepoSpec::parse(&url::Url::parse("https://github.com/serde-rs/serde").expect("repository URL parses"))
                    .expect("repository spec parses"),
            ),
        }),
    )
    .await;
    server
}

fn code_payload() -> CodePayload {
    CodePayload {
        source_files_analyzed: 50,
        source_files_with_errors: 0,
        production_lines: 5_000,
        test_lines: 3_000,
        comment_lines: 1_000,
        unsafe_count: 0,
        example_count: 10,
    }
}

async fn mount<T: serde::Serialize + 'static>(server: &MockServer, endpoint: &'static str, envelope: StatusEnvelope<T>) {
    Mock::given(method("GET"))
        .and(path(endpoint))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope))
        .mount(server)
        .await;
}
