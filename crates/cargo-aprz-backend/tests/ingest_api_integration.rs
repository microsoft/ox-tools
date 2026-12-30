// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::time::{Duration, UNIX_EPOCH};

use axum::http::header;
use cargo_aprz_backend::config::{IngestOptions, StorageOptions};
use cargo_aprz_backend::storage::TableClient;
use cargo_aprz_backend::{api_router, api_router_with_clock, ingest_with_store, run_refresh_sweep};
use cargo_aprz_protocol::{ArtifactEnvelope, ArtifactKind, DocsPayload, GitPayload, RepoSpec, artifact_blob_path};
use fetch::tokio::TokioDeps;
use fetch::{HttpClient, StatusCode};
use jiff::{Timestamp, ToSpan};
use serde::Serialize;
use tick::ClockControl;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;

use common::{ACCOUNT, Azurite, KEY};

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn ingest_streams_full_and_filtered_catalogs() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    _ = azurite.blob();
    _ = azurite.queue();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start().await;
    ingest(&azurite, &archives, Vec::new()).await;

    let full = cargo_aprz_backend::ingest::CatalogIndex::load_active(&store)
        .await
        .expect("catalog reads")
        .expect("catalog exists");
    assert!(full.crate_payload("alpha").expect("alpha reads").is_some());
    assert!(full.crate_payload("Beta").expect("Beta reads").is_some());
    assert_eq!(
        full.crate_payload("fixture-crate")
            .expect("fixture advisory reads")
            .expect("fixture advisory crate")
            .total_advisories
            .unmaintained_warning_count,
        1
    );
    assert_eq!(
        full.crate_payload("alpha").expect("alpha reads").expect("alpha catalog").downloads,
        17
    );
    assert_eq!(
        full.crate_payload("alpha").expect("alpha reads").expect("alpha catalog").owners[0].login,
        "new-name"
    );
    assert_eq!(
        full.crate_payload("alpha").expect("alpha reads").expect("alpha catalog").dependents,
        1
    );
    assert_eq!(full.crate_payload("Beta").expect("Beta reads").expect("Beta catalog").dependents, 1);
    assert_eq!(
        full.version_payload("fixture-crate", "1.0.0")
            .expect("fixture version reads")
            .expect("build version remains distinct")
            .advisories
            .unmaintained_warning_count,
        1
    );

    let first_generation = store
        .read_active_manifest()
        .await
        .expect("manifest reads")
        .expect("manifest exists");
    ingest(&azurite, &archives, Vec::new()).await;
    let second_generation = store
        .read_active_manifest()
        .await
        .expect("manifest reads after repeat")
        .expect("manifest exists after repeat");
    assert_ne!(first_generation, second_generation);

    ingest(&azurite, &archives, vec!["alp"]).await;
    let filtered = cargo_aprz_backend::ingest::CatalogIndex::load_active(&store)
        .await
        .expect("filtered catalog reads")
        .expect("filtered catalog exists");
    assert!(filtered.crate_payload("alpha").expect("alpha reads").is_some());
    assert!(filtered.crate_payload("Beta").expect("Beta reads").is_none());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn ingest_follows_wiremock_redirects() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start().await;
    let redirect = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/redirected-crates.tar.gz"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/crates.tar.gz", archives.server.uri())))
        .expect(1)
        .mount(&redirect)
        .await;
    let mut options = ingest_options(&azurite, &archives, Vec::new());
    let mut crates_url = Url::parse(&format!("{}/redirected-crates.tar.gz", redirect.uri())).expect("redirect URL");
    crates_url.set_username("user").expect("URL accepts username");
    crates_url.set_password(Some("password")).expect("URL accepts password");
    options.crates_dump_url = crates_url;

    ingest_with_store(&options, &store).await.expect("redirected ingest succeeds");

    let redirect_requests = redirect.received_requests().await.expect("redirect requests recorded");
    let redirect_request = redirect_requests
        .iter()
        .find(|request| request.url.path() == "/redirected-crates.tar.gz")
        .expect("redirect request exists");
    assert_eq!(
        redirect_request.headers.get("User-Agent").expect("redirect user agent").as_bytes(),
        b"cargo-aprz"
    );
    assert_eq!(
        redirect_request
            .headers
            .get("Authorization")
            .expect("initial authorization")
            .as_bytes(),
        b"Basic dXNlcjpwYXNzd29yZA=="
    );
    let destination_requests = archives.server.received_requests().await.expect("destination requests recorded");
    let destination_request = destination_requests
        .iter()
        .find(|request| request.url.path() == "/crates.tar.gz")
        .expect("destination request exists");
    assert_eq!(
        destination_request
            .headers
            .get("User-Agent")
            .expect("destination user agent")
            .as_bytes(),
        b"cargo-aprz"
    );
    assert!(!destination_request.headers.contains_key("Authorization"));

    assert!(
        cargo_aprz_backend::ingest::CatalogIndex::load_active(&store)
            .await
            .expect("catalog reads")
            .expect("catalog exists")
            .crate_payload("alpha")
            .expect("alpha reads")
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn ingest_accepts_version_downloads_before_versions() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start_with_crates(crates_archive_with_downloads_before_versions()).await;

    ingest(&azurite, &archives, Vec::new()).await;

    let index = cargo_aprz_backend::ingest::CatalogIndex::load_active(&store)
        .await
        .expect("catalog reads")
        .expect("catalog exists");
    let version = index
        .version_payload("alpha", "1.0.0")
        .expect("version reads")
        .expect("version exists");
    assert_eq!(version.monthly_downloads.iter().map(|month| month.downloads).sum::<u64>(), 9);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn catalog_index_random_accesses_versions_across_frames() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start_with_crates(crates_archive_with_many_versions()).await;

    ingest(&azurite, &archives, Vec::new()).await;

    let index = cargo_aprz_backend::ingest::CatalogIndex::load_active(&store)
        .await
        .expect("catalog reads")
        .expect("catalog exists");
    assert!(index.contains_version("alpha", "1.69.0"));
    assert_eq!(
        index
            .version_payload("alpha", "1.69.0")
            .expect("second frame reads")
            .expect("later version exists")
            .version,
        "1.69.0"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn missing_crates_table_does_not_replace_active_catalog() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start_with_crates(crates_archive_without_crates()).await;
    let valid_archives = ArchiveServer::start().await;
    ingest(&azurite, &valid_archives, Vec::new()).await;
    let active = store
        .read_active_manifest()
        .await
        .expect("manifest reads")
        .expect("manifest exists");

    let options = ingest_options(&azurite, &archives, Vec::new());
    assert!(ingest_with_store(&options, &store).await.is_err());

    assert_eq!(
        store
            .read_active_manifest()
            .await
            .expect("manifest still reads")
            .expect("manifest still exists"),
        active
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn api_serves_cached_catalog_while_background_reload_updates_it() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start().await;
    ingest(&azurite, &archives, vec!["alp"]).await;

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("API port binds");
    let address = listener.local_addr().expect("API address");
    let router = api_router(store.clone()).await.expect("router builds");
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("API serves");
    });
    let client = http_client();
    let base = format!("http://{address}");

    ingest(&azurite, &archives, Vec::new()).await;
    let stale = tokio::time::timeout(Duration::from_secs(2), client.get(format!("{base}/v1/crates/Beta")).fetch())
        .await
        .expect("the stale-catalog response does not wait for reload")
        .expect("stale-catalog request succeeds");
    assert_eq!(stale.status(), StatusCode::OK);
    assert_eq!(status_from_response(stale).await, "unavailable");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = client
                .get(format!("{base}/v1/crates/Beta"))
                .fetch()
                .await
                .expect("reloaded-catalog request succeeds");
            assert_eq!(response.status(), StatusCode::OK);
            if status_from_response(response).await == "ready" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background Catalog reload completes");

    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
#[expect(
    clippy::too_many_lines,
    reason = "one expensive Azurite fixture verifies the independent Origin state transitions as a sequence"
)]
async fn api_serves_catalog_and_worker_lifecycles() {
    let Some(azurite) = Azurite::start() else {
        return;
    };
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let archives = ArchiveServer::start().await;
    ingest(&azurite, &archives, Vec::new()).await;
    let clock = ClockControl::new_at(UNIX_EPOCH + Duration::from_hours(500_000));
    let origin_clock = clock.to_clock();

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("API port binds");
    let address = listener.local_addr().expect("API address");
    let server = tokio::spawn(async move {
        axum::serve(listener, api_router_with_clock(store, origin_clock).await.expect("router builds"))
            .await
            .expect("API serves");
    });
    let client = http_client();
    let base = format!("http://{address}");

    let catalog = client
        .get(format!("{base}/v1/crates/alpha"))
        .fetch()
        .await
        .expect("crate request succeeds");
    assert_eq!(catalog.status(), StatusCode::OK);
    assert_eq!(
        catalog.headers().get(header::CACHE_CONTROL).expect("cache header").as_bytes(),
        b"public, max-age=3600"
    );
    assert!(catalog.headers().contains_key(header::LAST_MODIFIED));
    assert_eq!(status_from_response(catalog).await, "ready");

    let missing = client
        .get(format!("{base}/v1/crates/missing"))
        .fetch()
        .await
        .expect("missing crate request succeeds");
    assert_eq!(
        missing.headers().get(header::CACHE_CONTROL).expect("cache header").as_bytes(),
        b"public, max-age=300"
    );
    assert_eq!(status_from_response(missing).await, "unavailable");

    let unindexed = client
        .get(format!("{base}/v1/repos/github.com/other/missing/git"))
        .fetch()
        .await
        .expect("unindexed request succeeds");
    assert_eq!(
        unindexed.headers().get(header::CACHE_CONTROL).expect("cache header").as_bytes(),
        b"public, max-age=300"
    );
    assert_eq!(status_from_response(unindexed).await, "unavailable");
    assert!(azurite.store().dequeue_ondemand(1, 60).await.expect("queue reads").is_empty());

    let code = client
        .get(format!("{base}/v1/crates/alpha/1.0.0/code"))
        .fetch()
        .await
        .expect("cold code request succeeds");
    assert_eq!(
        code.headers().get(header::CACHE_CONTROL).expect("cache header").as_bytes(),
        b"public, max-age=30"
    );
    assert_eq!(status_from_response(code).await, "pending");
    let first_jobs = azurite.store().dequeue_ondemand(2, 60).await.expect("ondemand queue reads");
    assert_eq!(first_jobs.len(), 1);
    let duplicate = client
        .get(format!("{base}/v1/crates/alpha/1.0.0/code"))
        .fetch()
        .await
        .expect("second cold request succeeds");
    assert_eq!(status_from_response(duplicate).await, "pending");
    assert!(
        azurite
            .store()
            .dequeue_ondemand(2, 60)
            .await
            .expect("ondemand duplicate check")
            .is_empty()
    );

    let now = 1_800_000_000;
    let docs_path = artifact_blob_path(ArtifactKind::Docs, "alpha", "1.0.0", None).expect("docs path");
    azurite
        .store()
        .write_artifact(&docs_path, &ArtifactEnvelope::<DocsPayload>::unavailable(now, now + 10))
        .await
        .expect("short-lived unavailable artifact writes");
    let near_expiry = client
        .get(format!("{base}/v1/crates/alpha/1.0.0/docs"))
        .fetch()
        .await
        .expect("near-expiry request succeeds");
    assert_eq!(
        near_expiry.headers().get(header::CACHE_CONTROL).expect("cache header").as_bytes(),
        b"public, max-age=300"
    );
    assert_eq!(status_from_response(near_expiry).await, "unavailable");

    clock.advance(Duration::from_secs(11));
    let expired = client
        .get(format!("{base}/v1/crates/alpha/1.0.0/docs"))
        .fetch()
        .await
        .expect("expired request succeeds");
    assert_eq!(status_from_response(expired).await, "pending");
    assert_eq!(
        azurite
            .store()
            .dequeue_ondemand(1, 60)
            .await
            .expect("expired retry queue reads")
            .len(),
        1
    );

    let repo = RepoSpec::from_parts("github.com", "owner", "alpha").expect("repository parses");
    let git_path = artifact_blob_path(ArtifactKind::Git, "", "", Some(&repo)).expect("git path");
    azurite
        .store()
        .write_artifact(
            &git_path,
            &ArtifactEnvelope::ready(
                now,
                GitPayload {
                    contributors: 1,
                    commits_last_90_days: 2,
                    commits_last_180_days: 3,
                    commits_last_365_days: 4,
                    commit_count: 5,
                    first_commit_at: now - 50,
                    last_commit_at: now,
                    workflows_detected: true,
                    miri_detected: false,
                    clippy_detected: true,
                },
            ),
        )
        .await
        .expect("ready git artifact writes");
    let ready = client
        .get(format!("{base}/v1/repos/github.com/owner/alpha/git"))
        .fetch()
        .await
        .expect("ready git request succeeds");
    assert_eq!(
        ready.headers().get(header::CACHE_CONTROL).expect("cache header").as_bytes(),
        b"public, max-age=86400"
    );
    assert!(ready.headers().contains_key(header::LAST_MODIFIED));
    assert_eq!(status_from_response(ready).await, "ready");
    let tracking: Vec<TrackingRow> = azurite
        .table()
        .query_entities(azurite.names().target_tracking_table(), None)
        .await
        .expect("tracking reads");
    assert!(tracking.iter().any(|row| row.partition_key.ends_with("git")));

    let health = client.get(format!("{base}/health")).fetch().await.expect("health request succeeds");
    assert_eq!(health.status(), StatusCode::OK);

    insert_tracking(
        &azurite.table(),
        azurite.names().target_tracking_table(),
        "git",
        repo.to_string(),
        now,
        now - 1,
    )
    .await;
    insert_tracking(
        &azurite.table(),
        azurite.names().target_tracking_table(),
        "hosting",
        "https://github.com/owner/alpha",
        now - 31 * 24 * 60 * 60,
        now - 1,
    )
    .await;
    insert_tracking(
        &azurite.table(),
        azurite.names().target_tracking_table(),
        "coverage",
        "https://github.com/owner/alpha",
        now,
        now + 1,
    )
    .await;
    insert_tracking(
        &azurite.table(),
        azurite.names().target_tracking_table(),
        "git",
        "https://github.com/unindexed/repo",
        now,
        now - 1,
    )
    .await;
    run_refresh_sweep(&azurite.store(), 100, now).await.expect("refresh scan succeeds");
    assert_eq!(azurite.store().dequeue_refresh(10, 60).await.expect("refresh queue reads").len(), 1);

    server.abort();
}

async fn ingest(azurite: &Azurite, archives: &ArchiveServer, filters: Vec<&str>) {
    let options = ingest_options(azurite, archives, filters);
    ingest_with_store(&options, &azurite.store()).await.expect("ingest succeeds");
}

fn ingest_options(azurite: &Azurite, archives: &ArchiveServer, filters: Vec<&str>) -> IngestOptions {
    ingest_options_for_path(azurite, archives, "/crates.tar.gz", filters)
}

fn ingest_options_for_path(azurite: &Azurite, archives: &ArchiveServer, crates_path: &str, filters: Vec<&str>) -> IngestOptions {
    IngestOptions {
        storage: storage_options(azurite),
        crates_dump_url: Url::parse(&format!("{}{}", archives.server.uri(), crates_path)).expect("crates URL"),
        rustsec_archive_url: Url::parse(&format!("{}/rustsec.tar.gz", archives.server.uri())).expect("rustsec URL"),
        filter_crates: filters.into_iter().map(str::to_owned).collect(),
    }
}

fn storage_options(azurite: &Azurite) -> StorageOptions {
    StorageOptions {
        storage_account: ACCOUNT.to_owned(),
        storage_container: azurite.names().container().to_owned(),
        storage_endpoint: None,
        storage_blob_endpoint: Some(azurite.endpoints.blob("")),
        storage_table_endpoint: Some(azurite.endpoints.table("")),
        storage_queue_endpoint: Some(azurite.endpoints.queue("")),
        storage_key: Some(KEY.to_owned()),
    }
}

fn http_client() -> HttpClient {
    HttpClient::builder_tokio(TokioDeps::default())
        .tls_options(fetch::tls::TlsOptions::new_rustls())
        .insecure_allow_http()
        .build()
}

async fn status_from_response(response: fetch::HttpResponse) -> String {
    let body = response.into_body().into_bytes().await.expect("response body").to_bytes();
    serde_json::from_slice::<serde_json::Value>(&body).expect("JSON response")["status"]
        .as_str()
        .expect("status string")
        .to_owned()
}

/// Hosts deterministic synthetic bulk inputs for ingest.
struct ArchiveServer {
    server: MockServer,
}

impl ArchiveServer {
    async fn start() -> Self {
        Self::start_with_crates(crates_archive()).await
    }

    async fn start_with_crates(crates_archive: Vec<u8>) -> Self {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(crates_archive))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rustsec.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(rustsec_archive()))
            .mount(&server)
            .await;
        Self { server }
    }
}

fn crates_archive() -> Vec<u8> {
    archive(&crates_archive_entries())
}

fn crates_archive_with_downloads_before_versions() -> Vec<u8> {
    let yesterday = (Timestamp::now() - 24.hours()).to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    let mut entries = crates_archive_entries()
        .into_iter()
        .map(|(name, body)| (name.to_owned(), body.to_owned()))
        .collect::<Vec<_>>();
    entries.remove(
        entries
            .iter()
            .position(|(name, _)| name == "dump/data/version_downloads.csv")
            .expect("downloads table exists"),
    );
    let versions = entries
        .iter()
        .position(|(name, _)| name == "dump/data/versions.csv")
        .expect("versions table exists");
    entries.insert(
        versions,
        (
            "dump/data/version_downloads.csv".to_owned(),
            format!("version_id,downloads,date\n10,9,{yesterday}\n11,2,{yesterday}\n20,5,{yesterday}\n"),
        ),
    );
    archive_owned(&entries)
}

fn crates_archive_with_many_versions() -> Vec<u8> {
    let mut entries = crates_archive_entries()
        .into_iter()
        .map(|(name, body)| (name.to_owned(), body.to_owned()))
        .collect::<Vec<_>>();
    let (_, versions) = entries
        .iter_mut()
        .find(|(name, _)| name == "dump/data/versions.csv")
        .expect("versions table exists");
    for minor in 1..=70 {
        writeln!(
            versions,
            "{},1,1.{minor}.0,0,2021,2026-01-01T00:00:00Z,2026-01-01T00:00:00Z,generated,\"{{}}\",MIT,1.80,f,,",
            100 + minor
        )
        .expect("version fixture writes");
    }
    archive_owned(&entries)
}

fn crates_archive_without_crates() -> Vec<u8> {
    let entries = crates_archive_entries()
        .into_iter()
        .filter(|(name, _)| *name != "dump/data/crates.csv")
        .collect::<Vec<_>>();
    archive(&entries)
}

fn crates_archive_entries() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "dump/data/crates.csv",
            "id,name,created_at,updated_at,repository\n1,alpha,2025-01-01T00:00:00Z,2026-01-01T00:00:00Z,https://github.com/Owner/Alpha\n2,Beta,2025-02-01T00:00:00Z,2026-01-02T00:00:00Z,https://github.com/owner/beta\n3,fixture-crate,2025-03-01T00:00:00Z,2026-01-03T00:00:00Z,\n",
        ),
        (
            "dump/data/versions.csv",
            "id,crate_id,num,downloads,edition,created_at,updated_at,description,features,license,rust_version,yanked,documentation,homepage\n10,1,1.0.0,17,2021,2025-01-02T00:00:00Z,2026-01-01T00:00:00Z,alpha,\"{}\",MIT,1.80,f,,\n11,1,1.0.0+build.7,3,2021,2025-01-03T00:00:00Z,2026-01-01T00:00:00Z,build,\"{}\",MIT,1.80,f,,\n20,2,2.0.0,5,2021,2025-02-02T00:00:00Z,2026-01-02T00:00:00Z,beta,\"{}\",MIT,1.80,f,,\n30,3,1.0.0,1,2021,2025-03-02T00:00:00Z,2026-01-03T00:00:00Z,fixture,\"{}\",MIT,1.80,f,,\n",
        ),
        (
            "dump/data/users.csv",
            "id,username,gh_login,name\n7,new-name,legacy-name,New Owner\n",
        ),
        ("dump/data/teams.csv", "id,login,name\n"),
        ("dump/data/categories.csv", "id,slug\n"),
        ("dump/data/keywords.csv", "id,keyword\n"),
        ("dump/data/crate_owners.csv", "crate_id,owner_kind,owner_id\n1,0,7\n"),
        ("dump/data/crates_categories.csv", "crate_id,category_id\n"),
        ("dump/data/crates_keywords.csv", "crate_id,keyword_id\n"),
        ("dump/data/dependencies.csv", "version_id,crate_id\n10,2\n11,2\n20,1\n"),
        (
            "dump/data/version_downloads.csv",
            "version_id,downloads,date\n10,9,2026-01-01\n11,2,2026-01-02\n20,5,2026-01-02\n",
        ),
        ("dump/data/crate_downloads.csv", "crate_id,downloads\n1,17\n2,5\n3,1\n"),
    ]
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
        header.set_path(name).expect("archive path");
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, body.as_bytes()).expect("archive entry");
    }
    builder.into_inner().expect("tar writer").finish().expect("gzip writer")
}

fn archive_owned(entries: &[(String, String)]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut builder = tar::Builder::new(encoder);
    for (name, body) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_path(name).expect("archive path");
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, body.as_bytes()).expect("archive entry");
    }
    builder.into_inner().expect("tar writer").finish().expect("gzip writer")
}

#[derive(Debug, Serialize)]
struct TrackingRow {
    #[serde(rename = "PartitionKey")]
    partition_key: String,
    #[serde(rename = "RowKey")]
    row_key: String,
    #[serde(rename = "last_requested_at@odata.type")]
    last_requested_at_type: String,
    #[serde(rename = "next_refresh_at@odata.type")]
    next_refresh_at_type: String,
    #[serde(serialize_with = "serialize_int64")]
    last_requested_at: i64,
    #[serde(serialize_with = "serialize_int64")]
    next_refresh_at: i64,
}

async fn insert_tracking(
    table: &TableClient,
    table_name: &str,
    kind: &str,
    target: impl Into<String>,
    last_requested_at: i64,
    next_refresh_at: i64,
) {
    let target = target.into();
    let partition_key = cargo_aprz_protocol::encode_storage_key(kind);
    let row_key = cargo_aprz_protocol::encode_storage_key(&target);
    table
        .upsert_entity(
            table_name,
            &partition_key,
            &row_key,
            &TrackingRow {
                partition_key: partition_key.clone(),
                row_key: row_key.clone(),
                last_requested_at_type: "Edm.Int64".to_owned(),
                next_refresh_at_type: "Edm.Int64".to_owned(),
                last_requested_at,
                next_refresh_at,
            },
        )
        .await
        .expect("tracking entity writes");
}

impl<'de> serde::Deserialize<'de> for TrackingRow {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Wire {
            #[serde(rename = "PartitionKey")]
            partition_key: String,
            #[serde(rename = "RowKey")]
            row_key: String,
            #[serde(deserialize_with = "integer")]
            last_requested_at: i64,
            #[serde(deserialize_with = "integer")]
            next_refresh_at: i64,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            partition_key: wire.partition_key,
            row_key: wire.row_key,
            last_requested_at_type: "Edm.Int64".to_owned(),
            next_refresh_at_type: "Edm.Int64".to_owned(),
            last_requested_at: wire.last_requested_at,
            next_refresh_at: wire.next_refresh_at,
        })
    }
}

fn integer<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Value {
        String(String),
        Number(i64),
    }

    match Value::deserialize(deserializer)? {
        Value::String(value) => value.parse().map_err(serde::de::Error::custom),
        Value::Number(value) => Ok(value),
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde's serialize_with helper contract requires a reference"
)]
fn serialize_int64<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&value.to_string())
}
