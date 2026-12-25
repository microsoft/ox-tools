// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![cfg(not(miri))]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use core::num::NonZeroUsize;
use core::time::Duration;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use cargo_aprz_backend::config::{IngestOptions, StorageOptions};
use cargo_aprz_backend::storage::{FactStore, StorageAuth, StorageEndpoints};
use cargo_aprz_backend::workers::Dispatcher;
use cargo_aprz_backend::workers::providers::{FixedRepoCloneUrlResolver, ProviderConfig};
use cargo_aprz_backend::{api_router, ingest_with_store};
use fetch::HttpClient;
use fetch::tokio::TokioDeps;
use jiff::ToSpan;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT: &str = "devstoreaccount1";
const KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
const AZURITE_VERSION: &str = "3.35.0";
const VERSION: &str = "1.2.3";

#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "the end-to-end contract deliberately coordinates every backend role"
)]
async fn cli_appraises_through_real_backend_roles() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("storage schema");
    let upstream = Upstream::start().await;
    let repository = bare_repository();
    let ingest = IngestOptions {
        storage: storage_options(&azurite),
        crates_dump_url: url::Url::parse(&format!("{}/crates.tar.gz", upstream.server.uri())).unwrap(),
        rustsec_archive_url: url::Url::parse(&format!("{}/rustsec.tar.gz", upstream.server.uri())).unwrap(),
        filter_crates: vec!["serde".to_owned(), "unready".to_owned()],
    };
    ingest_with_store(&ingest, &store).await.expect("catalog ingest succeeds");

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("API listener binds");
    let api_address = listener.local_addr().expect("API address");
    let server = tokio::spawn(async move {
        axum::serve(listener, api_router(store).await.expect("API router"))
            .await
            .expect("API server");
    });

    let backend_url = format!("http://{api_address}");
    let http = HttpClient::builder_tokio(TokioDeps::default())
        .tls_options(fetch::tls::TlsOptions::new_rustls())
        .insecure_allow_http()
        .build();
    for endpoint in [
        "/v1/crates/serde/1.2.3/code",
        "/v1/crates/serde/1.2.3/docs",
        "/v1/repos/github.com/serde-rs/serde/git",
        "/v1/repos/github.com/serde-rs/serde/hosting",
        "/v1/repos/github.com/serde-rs/serde/coverage",
        "/v1/crates/unready/1.2.3/code",
        "/v1/crates/unready/1.2.3/docs",
    ] {
        let response = http
            .request(fetch::Method::GET, format!("{backend_url}{endpoint}"))
            .fetch()
            .await
            .expect("warm-up request");
        assert_eq!(response.status(), fetch::StatusCode::OK);
    }

    let base = url::Url::parse(&upstream.server.uri()).unwrap();
    let dispatcher = Dispatcher::new(
        azurite.store(),
        ProviderConfig {
            crates_download_base_url: base.clone(),
            docs_rs_base_url: base.clone(),
            github_base_url: base.clone(),
            codeberg_base_url: base.clone(),
            codecov_base_url: base,
            github_unauthenticated_pace: Duration::ZERO,
            repo_clone_url_resolver: Arc::new(FixedRepoCloneUrlResolver::new(
                url::Url::from_file_path(&repository.path).expect("bare repository URL"),
            )),
        },
        Vec::new(),
        NonZeroUsize::new(8).expect("bounded worker concurrency"),
        2,
        100,
    );
    let mut processed: usize = 0;
    for _ in 0..8 {
        processed = processed.saturating_add(dispatcher.process_once(jiff_now_secs()).await.expect("worker batch").processed);
        if processed >= 7 {
            break;
        }
    }
    assert_eq!(processed, 7);

    let console = cargo_aprz()
        .args([
            "aprz",
            "crates",
            "serde@1.2.3",
            "--backend-url",
            &backend_url,
            "--wait-timeout",
            "10s",
            "--color",
            "never",
            "--console",
        ])
        .output()
        .expect("CLI starts");
    assert!(console.status.success(), "stderr:\n{}", String::from_utf8_lossy(&console.stderr));
    let stdout = String::from_utf8_lossy(&console.stdout);
    for expected in [
        "serde",
        "1.2.3",
        "usage.total_downloads",
        "advisories.version_unsound_warnings",
        "docs.public_api_coverage_percentage",
        "activity.commits_last_90_days",
        "trust.code_coverage_percentage",
    ] {
        assert!(stdout.contains(expected), "missing {expected} in:\n{stdout}");
    }

    let report_dir = tempfile::tempdir().expect("temporary report directory");
    let report_path = report_dir.path().join("serde.json");
    let json = cargo_aprz()
        .args([
            "aprz",
            "crates",
            "serde@1.2.3",
            "--backend-url",
            &backend_url,
            "--wait-timeout",
            "10s",
            "--json",
            report_path.to_str().expect("UTF-8 report path"),
        ])
        .output()
        .expect("CLI starts");
    assert!(json.status.success(), "stderr:\n{}", String::from_utf8_lossy(&json.stderr));
    let report: serde_json::Value = serde_json::from_slice(&std::fs::read(report_path).expect("JSON report")).expect("report JSON");
    assert_eq!(report["crates"][0]["name"], "serde");
    assert_eq!(report["crates"][0]["metrics"]["trust.code_coverage_percentage"], 73.5);
    assert_eq!(report["crates"][0]["metrics"]["usage.version_downloads_last_90_days"], 100);
    assert!(report["crates"][0]["appraisal"].is_object());

    let unavailable = cargo_aprz()
        .args([
            "aprz",
            "crates",
            "unready@1.2.3",
            "--backend-url",
            &backend_url,
            "--wait-timeout",
            "10s",
            "--error-if-high-risk",
        ])
        .output()
        .expect("CLI starts");
    assert!(
        unavailable.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&unavailable.stderr)
    );

    server.abort();
}

fn cargo_aprz() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cargo-aprz"))
}

fn jiff_now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn storage_options(azurite: &Azurite) -> StorageOptions {
    StorageOptions {
        storage_account: ACCOUNT.to_owned(),
        storage_container: "aprz-e2e".to_owned(),
        storage_endpoint: None,
        storage_blob_endpoint: Some(azurite.endpoints.blob("")),
        storage_table_endpoint: Some(azurite.endpoints.table("")),
        storage_queue_endpoint: Some(azurite.endpoints.queue("")),
        storage_key: Some(KEY.to_owned()),
    }
}

struct Azurite {
    child: Child,
    _location: tempfile::TempDir,
    endpoints: StorageEndpoints,
}

impl Azurite {
    fn start() -> Self {
        let location = tempfile::tempdir().expect("Azurite location");
        let entry = cached_azurite();
        let blob_listener = reserve_port_listener();
        let queue_listener = reserve_port_listener();
        let table_listener = reserve_port_listener();
        let blob = blob_listener.local_addr().expect("blob listener address").port();
        let queue = queue_listener.local_addr().expect("queue listener address").port();
        let table = table_listener.local_addr().expect("table listener address").port();
        drop(blob_listener);
        drop(queue_listener);
        drop(table_listener);
        let child = Command::new(if cfg!(windows) { "node.exe" } else { "node" })
            .arg(entry)
            .args([
                "--location",
                location.path().to_str().expect("UTF-8 Azurite path"),
                "--blobPort",
                &blob.to_string(),
                "--queuePort",
                &queue.to_string(),
                "--tablePort",
                &table.to_string(),
                "--skipApiVersionCheck",
                "--silent",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("Azurite starts");
        let mut azurite = Self {
            child,
            _location: location,
            endpoints: StorageEndpoints::azurite(ACCOUNT, blob, table, queue).expect("Azurite endpoints"),
        };
        wait_for_ports(&mut azurite.child, blob, queue, table);
        azurite
    }

    fn store(&self) -> FactStore {
        FactStore::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("Azurite key"),
            "aprz-e2e",
        )
    }
}

impl Drop for Azurite {
    fn drop(&mut self) {
        _ = self.child.kill();
        _ = self.child.wait();
    }
}

/// Holds a local port so later listeners cannot select it before Azurite starts.
fn reserve_port_listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("reserved port")
}

fn wait_for_ports(child: &mut Child, blob: u16, queue: u16, table: u16) {
    let deadline = Instant::now() + Duration::from_mins(2);
    loop {
        assert!(child.try_wait().expect("Azurite state").is_none(), "Azurite exited");
        if [blob, queue, table].into_iter().all(port_is_ready) {
            return;
        }
        assert!(Instant::now() < deadline, "Azurite did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn port_is_ready(port: u16) -> bool {
    std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
}

fn cached_azurite() -> PathBuf {
    if let Ok(path) = std::env::var("AZURITE_JS") {
        return PathBuf::from(path);
    }
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
    let cache = String::from_utf8(
        Command::new(npm)
            .args(["config", "get", "cache"])
            .output()
            .expect("npm cache query")
            .stdout,
    )
    .expect("npm cache path")
    .trim()
    .to_owned();
    if let Some(path) = find_cached_azurite(Path::new(&cache)) {
        return path;
    }
    let status = Command::new(npx)
        .args(["--yes", &format!("azurite@{AZURITE_VERSION}"), "--version"])
        .status()
        .expect("npx starts");
    assert!(status.success(), "Azurite installation");
    find_cached_azurite(Path::new(&cache)).expect("cached Azurite entry point")
}

fn find_cached_azurite(cache: &Path) -> Option<PathBuf> {
    std::fs::read_dir(cache.join("_npx"))
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| {
            let package = entry.path().join("node_modules").join("azurite");
            let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
            (metadata["version"].as_str()? == AZURITE_VERSION).then(|| package.join("dist").join("src").join("azurite.js"))
        })
}

struct Upstream {
    server: MockServer,
}

impl Upstream {
    async fn start() -> Self {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(crates_archive()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rustsec.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(rustsec_archive()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/serde/serde-1.2.3.crate"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(crate_archive("serde")))
            .mount(&server)
            .await;
        let docs = serde_json::to_vec(&rustdoc_json()).expect("rustdoc JSON");
        Mock::given(method("GET"))
            .and(path("/crate/serde/1.2.3/json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(zstd::stream::encode_all(docs.as_slice(), 3).expect("rustdoc JSON compresses")),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/serde-rs/serde"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "stargazers_count": 10000,
                "forks_count": 1000,
                "subscribers_count": 200
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/serde-rs/serde/issues"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "created_at": "2026-01-01T00:00:00Z",
                "closed_at": null,
                "state": "open",
                "labels": [{"name": "bug"}]
            }])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v2/github/serde-rs/repos/serde"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"totals": {"coverage": 73.5}})))
            .mount(&server)
            .await;
        Self { server }
    }
}

fn crates_archive() -> Vec<u8> {
    let yesterday = (jiff::Timestamp::now() - 24.hours())
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date();
    let version_downloads = format!("version_id,downloads,date\n10,100,{yesterday}\n20,1,{yesterday}\n");
    archive(&[
        (
            "dump/data/crates.csv",
            "id,name,created_at,updated_at,repository\n1,serde,2020-01-01T00:00:00Z,2026-01-01T00:00:00Z,https://github.com/serde-rs/serde\n2,unready,2020-02-01T00:00:00Z,2026-01-02T00:00:00Z,\n",
        ),
        (
            "dump/data/versions.csv",
            "id,crate_id,num,downloads,edition,created_at,updated_at,description,features,license,rust_version,yanked,documentation,homepage\n10,1,1.2.3,500,2021,2020-01-02T00:00:00Z,2026-01-01T00:00:00Z,serde,\"{}\",MIT,1.70,f,,\n20,2,1.2.3,5,2021,2020-02-02T00:00:00Z,2026-01-02T00:00:00Z,unready,\"{}\",MIT,1.70,f,,\n",
        ),
        ("dump/data/users.csv", "id,username,gh_login,name\n1,serde-rs,,Serde\n"),
        ("dump/data/teams.csv", "id,login,name\n"),
        ("dump/data/categories.csv", "id,slug\n"),
        ("dump/data/keywords.csv", "id,keyword\n1,serialization\n"),
        ("dump/data/crate_owners.csv", "crate_id,owner_kind,owner_id\n1,0,1\n"),
        ("dump/data/crates_categories.csv", "crate_id,category_id\n"),
        ("dump/data/crates_keywords.csv", "crate_id,keyword_id\n1,1\n"),
        ("dump/data/dependencies.csv", "version_id,crate_id\n"),
        ("dump/data/version_downloads.csv", version_downloads.as_str()),
        ("dump/data/crate_downloads.csv", "crate_id,downloads\n1,500\n2,5\n"),
    ])
}

fn rustsec_archive() -> Vec<u8> {
    archive(&[(
        "advisory-db-main/crates/fixture-crate/RUSTSEC-2020-0001.md",
        include_str!("../../cargo-aprz-lib/tests/fixtures/advisories/database/crates/fixture-crate/RUSTSEC-2020-0001.md"),
    )])
}

fn archive(entries: &[(&str, &str)]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (name, body) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).expect("tar entry path");
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, body.as_bytes()).expect("tar entry");
    }
    builder.into_inner().expect("tar archive").finish().expect("gzip archive")
}

fn crate_archive(name: &str) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    let root = format!("{name}-{VERSION}");
    append_file(
        &mut builder,
        &format!("{root}/Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"{VERSION}\"\nedition = \"2021\"\n"),
    );
    append_file(
        &mut builder,
        &format!("{root}/src/lib.rs"),
        "/// Value.\npub fn value() -> u32 { 1 }\n\n#[test]\nfn unit() { assert_eq!(value(), 1); }\n",
    );
    builder.into_inner().expect("crate tar").finish().expect("crate gzip")
}

fn append_file<W: Write>(builder: &mut tar::Builder<W>, path: &str, content: &str) {
    let mut header = tar::Header::new_gnu();
    header.set_path(path).expect("tar entry path");
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, path, content.as_bytes()).expect("crate file");
}

fn rustdoc_json() -> serde_json::Value {
    serde_json::json!({
        "format_version": 57,
        "root": 0,
        "crate_version": VERSION,
        "includes_private": false,
        "index": {
            "0": {
                "id": 0,
                "crate_id": 0,
                "name": "serde",
                "span": null,
                "visibility": "public",
                "docs": "Serde crate.\n\n```rust\nvalue();\n```",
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
                "inner": {"struct": {
                    "kind": {"plain": {"fields": [], "has_stripped_fields": false}},
                    "generics": {"params": [], "where_predicates": []},
                    "impls": []
                }}
            }
        },
        "paths": {"0": {"crate_id": 0, "path": ["serde"], "kind": "module"}},
        "external_crates": {},
        "target": {"triple": "x86_64-pc-windows-msvc", "target_features": []}
    })
}

struct RepositoryFixture {
    path: PathBuf,
    _root: Arc<tempfile::TempDir>,
}

fn bare_repository() -> RepositoryFixture {
    let root = Arc::new(tempfile::tempdir().expect("Git root"));
    let work = root.path().join("work");
    std::fs::create_dir_all(work.join(".github/workflows")).expect("workflow directory");
    std::fs::write(
        work.join(".github/workflows/ci.yml"),
        "steps:\n  - run: cargo miri test\n  - run: cargo clippy\n",
    )
    .expect("workflow fixture");
    std::fs::write(work.join("README.md"), "serde\n").expect("README fixture");
    run_git(&work, &["init", "-b", "main"]);
    git_commit(&work);
    let bare = root.path().join("serde.git");
    run_git(
        root.path(),
        &[
            "clone",
            "--bare",
            work.to_str().expect("UTF-8 Git work path"),
            bare.to_str().expect("UTF-8 bare path"),
        ],
    );
    RepositoryFixture { path: bare, _root: root }
}

fn git_commit(work: &Path) {
    run_git(work, &["add", "."]);
    let output = Command::new("git")
        .args(["commit", "-m", "fixture"])
        .current_dir(work)
        .env("GIT_AUTHOR_NAME", "E2E Test")
        .env("GIT_AUTHOR_EMAIL", "e2e@example.test")
        .env("GIT_COMMITTER_NAME", "E2E Test")
        .env("GIT_COMMITTER_EMAIL", "e2e@example.test")
        .env("GIT_AUTHOR_DATE", "2025-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2025-01-01T00:00:00Z")
        .output()
        .expect("Git commit");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn run_git(directory: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("Git starts");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}
