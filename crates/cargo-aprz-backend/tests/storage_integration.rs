// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use cargo_aprz_backend::storage::{
    BlobClient, CatalogGenerationBlobs, ClaimOutcome, FactStore, JobMessage, QueueClient, StorageAuth, StorageEndpoints, TableClient,
};
use cargo_aprz_protocol::{ArtifactEnvelope, CatalogBlobKind};
use serde::{Deserialize, Serialize};

const ACCOUNT: &str = "devstoreaccount1";
const KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
const AZURITE_VERSION: &str = "3.35.0";

/// Owns an isolated Azurite process and its storage location.
struct Azurite {
    child: Child,
    _location: tempfile::TempDir,
    endpoints: StorageEndpoints,
}

impl Azurite {
    fn start() -> Self {
        let (blob_listener, table_listener, queue_listener) = (
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("ephemeral Blob port binds"),
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("ephemeral Table port binds"),
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("ephemeral Queue port binds"),
        );
        let blob_port = blob_listener.local_addr().expect("Blob address").port();
        let table_port = table_listener.local_addr().expect("Table address").port();
        let queue_port = queue_listener.local_addr().expect("Queue address").port();
        drop((blob_listener, table_listener, queue_listener));

        let location = tempfile::tempdir().expect("Azurite temporary directory");
        let azurite = cached_azurite();
        let endpoints = StorageEndpoints::azurite(ACCOUNT, blob_port, table_port, queue_port).expect("Azurite endpoints parse");
        let mut command = Command::new(if cfg!(windows) { "node.exe" } else { "node" });
        command.arg(azurite).args([
            "--location",
            location.path().to_str().expect("UTF-8 Azurite location"),
            "--blobPort",
            &blob_port.to_string(),
            "--tablePort",
            &table_port.to_string(),
            "--queuePort",
            &queue_port.to_string(),
            "--skipApiVersionCheck",
        ]);
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("Azurite process starts");
        let mut azurite = Self {
            child,
            _location: location,
            endpoints,
        };
        let (ready, receiver) = mpsc::channel();
        for stream in [
            azurite.child.stdout.take().map(|stream| Box::new(stream) as Box<dyn Read + Send>),
            azurite.child.stderr.take().map(|stream| Box::new(stream) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let ready = ready.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    _ = ready.send(line);
                }
            });
        }
        wait_for_azurite(&mut azurite.child, &receiver);
        azurite
    }

    fn store(&self) -> FactStore {
        FactStore::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
            "aprz-integration",
        )
    }

    fn table(&self) -> TableClient {
        TableClient::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
        )
    }

    fn blob(&self) -> BlobClient {
        BlobClient::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
            "aprz-integration",
        )
    }

    fn queue(&self) -> QueueClient {
        QueueClient::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
        )
    }
}

fn cached_azurite() -> PathBuf {
    if let Ok(path) = std::env::var("AZURITE_JS") {
        return PathBuf::from(path);
    }

    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let cache_output = Command::new(npm)
        .args(["config", "get", "cache"])
        .output()
        .expect("npm cache path is available");
    assert!(cache_output.status.success(), "npm cache query succeeds");
    let cache = PathBuf::from(String::from_utf8(cache_output.stdout).expect("npm cache path is UTF-8").trim());
    if let Some(path) = find_cached_azurite(&cache) {
        return path;
    }

    let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
    let status = Command::new(npx)
        .args(["--yes", &format!("azurite@{AZURITE_VERSION}"), "--version"])
        .status()
        .expect("npx installs Azurite");
    assert!(status.success(), "npx installs Azurite successfully");
    find_cached_azurite(&cache).expect("npx cache contains the Azurite entry point")
}

fn find_cached_azurite(cache: &std::path::Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(cache.join("_npx")).ok()?;
    entries.filter_map(Result::ok).find_map(|entry| {
        let package = entry.path().join("node_modules").join("azurite");
        let package_json: serde_json::Value = serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
        if package_json.get("version")?.as_str()? != AZURITE_VERSION {
            return None;
        }
        let path = package.join("dist").join("src").join("azurite.js");
        path.is_file().then_some(path)
    })
}

impl Drop for Azurite {
    fn drop(&mut self) {
        _ = self.child.kill();
        _ = self.child.wait();
    }
}

fn wait_for_azurite(child: &mut Child, receiver: &mpsc::Receiver<String>) {
    let mut output = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_mins(2);
    loop {
        assert!(
            child.try_wait().expect("Azurite status is readable").is_none(),
            "Azurite exited during startup: {}",
            output.join("\n")
        );
        let line = receiver.recv_timeout(Duration::from_secs(1)).ok();
        if let Some(line) = line {
            output.push(line);
            if output.iter().filter(|line| line.contains("successfully listening")).count() >= 3 {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Azurite did not report readiness: {}",
            output.join("\n")
        );
    }
}

fn generation(label: &str) -> CatalogGenerationBlobs {
    CatalogGenerationBlobs {
        crates: format!("{label}-crates").into_bytes(),
        versions: format!("{label}-versions").into_bytes(),
        repositories: format!("{label}-repos").into_bytes(),
        advisories: format!("{label}-advisories").into_bytes(),
        generation: format!("{label}-generation").into_bytes(),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn catalog_publish_flips_manifest_and_prunes_old_generations() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");

    for generation_number in 0..11 {
        let generation_id = format!("2026-01-{generation_number:02}");
        store
            .publish_catalog_generation(&generation_id, i64::from(generation_number), generation(&generation_id))
            .await
            .expect("generation publishes");
    }

    let manifest = store
        .read_active_manifest()
        .await
        .expect("manifest reads")
        .expect("manifest exists");
    assert_eq!(manifest.generation_id, "2026-01-10");
    for kind in [
        CatalogBlobKind::Crates,
        CatalogBlobKind::Versions,
        CatalogBlobKind::Repositories,
        CatalogBlobKind::Advisories,
        CatalogBlobKind::Generation,
    ] {
        assert!(
            store
                .read_generation_blob("2026-01-10", kind)
                .await
                .expect("generation member reads")
                .is_some()
        );
    }
    assert!(
        store
            .read_generation_blob("2026-01-00", CatalogBlobKind::Crates)
            .await
            .expect("pruned generation reads")
            .is_none()
    );
    assert!(
        store
            .read_generation_blob("2026-01-01", CatalogBlobKind::Crates)
            .await
            .expect("pruned generation reads")
            .is_none()
    );
    let names = azurite.blob().list_blobs("catalog/").await.expect("catalog blobs list");
    let generations: std::collections::BTreeSet<_> = names.iter().filter_map(|name| name.split('/').nth(1)).collect();
    assert_eq!(generations.len(), 9);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn catalog_pruning_preserves_an_older_active_generation() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");

    for generation_number in 1..=9 {
        let generation_id = format!("g{generation_number}");
        store
            .publish_catalog_generation(&generation_id, generation_number, generation(&generation_id))
            .await
            .expect("historical generation publishes");
    }
    store
        .publish_catalog_generation("g0", 10, generation("g0"))
        .await
        .expect("older generation becomes active");

    assert_eq!(
        store
            .read_active_manifest()
            .await
            .expect("manifest reads")
            .expect("manifest exists")
            .generation_id,
        "g0"
    );
    assert!(
        store
            .read_generation_blob("g0", CatalogBlobKind::Crates)
            .await
            .expect("active generation reads")
            .is_some()
    );
    let names = azurite.blob().list_blobs("catalog/").await.expect("catalog blobs list");
    let generations: std::collections::BTreeSet<_> = names.iter().filter_map(|name| name.split('/').nth(1)).collect();
    assert_eq!(generations.len(), 9);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn catalog_republish_does_not_replace_generation_or_manifest() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");

    store
        .publish_catalog_generation("existing", 1, generation("original"))
        .await
        .expect("existing generation publishes");
    store
        .publish_catalog_generation("active", 2, generation("active"))
        .await
        .expect("active generation publishes");
    assert!(
        store
            .publish_catalog_generation("existing", 3, generation("replacement"))
            .await
            .is_err()
    );

    assert_eq!(
        store
            .read_generation_blob("existing", CatalogBlobKind::Crates)
            .await
            .expect("original generation reads"),
        Some(b"original-crates".to_vec())
    );
    assert_eq!(
        store
            .read_active_manifest()
            .await
            .expect("manifest reads")
            .expect("manifest exists")
            .generation_id,
        "active"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn shared_key_blob_paths_round_trip_percent_encoded_segments() {
    let azurite = Azurite::start();
    let blob = azurite.blob();
    blob.ensure_container().await.expect("container exists");

    let path = "worker-artifacts/1.2.3%2Bbuild/data";
    blob.put_blob(path, b"encoded path".as_slice()).await.expect("blob writes");
    assert_eq!(
        blob.get_blob(path).await.expect("blob reads").expect("blob exists").as_ref(),
        b"encoded path"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn artifacts_round_trip_ready_and_unavailable_states() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");

    let ready = ArtifactEnvelope::ready(100, ExampleArtifact { value: 42 });
    store
        .write_artifact("worker-artifacts/code/example.json", &ready)
        .await
        .expect("ready artifact writes");
    assert_eq!(
        store
            .read_artifact("worker-artifacts/code/example.json")
            .await
            .expect("ready artifact reads"),
        Some(ready)
    );

    let unavailable = ArtifactEnvelope::<ExampleArtifact>::unavailable(200, 3800);
    store
        .write_artifact("worker-artifacts/docs/example.json", &unavailable)
        .await
        .expect("unavailable artifact writes");
    assert_eq!(
        store
            .read_artifact("worker-artifacts/docs/example.json")
            .await
            .expect("unavailable artifact reads"),
        Some(unavailable)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn claims_reject_active_work_take_over_expiry_and_release() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");

    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 100, 30, "first")
            .await
            .expect("initial claim"),
        ClaimOutcome::Acquired
    );
    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 110, 30, "second")
            .await
            .expect("active claim check"),
        ClaimOutcome::Rejected
    );
    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 130, 30, "third")
            .await
            .expect("expired claim takeover"),
        ClaimOutcome::Acquired
    );
    store
        .release_claim("hosting", "github.com/example/repo", "third")
        .await
        .expect("claim releases");
    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 140, 30, "fourth")
            .await
            .expect("released claim reacquires"),
        ClaimOutcome::Acquired
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn expired_worker_cannot_release_a_new_claim_owner() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");

    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 100, 30, "expired-worker")
            .await
            .expect("initial claim"),
        ClaimOutcome::Acquired
    );
    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 130, 30, "new-owner")
            .await
            .expect("claim takeover"),
        ClaimOutcome::Acquired
    );
    store
        .release_claim("hosting", "github.com/example/repo", "expired-worker")
        .await
        .expect("mismatched release is harmless");
    assert_eq!(
        store
            .try_acquire_claim("hosting", "github.com/example/repo", 140, 30, "contender")
            .await
            .expect("active claim remains owned"),
        ClaimOutcome::Rejected
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn tracking_throttles_activity_and_selects_only_active_refresh_kinds() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let now = 4_000_000;

    for kind in ["git", "coverage", "hosting", "code", "docs"] {
        store.record_target_activity(kind, kind, 1_000, 10).await.expect("target records");
    }
    store
        .record_target_activity("git", "git", 1_001, 999)
        .await
        .expect("throttled target records");
    let entity: (TrackingEntity, String) = azurite
        .table()
        .get_entity("TargetTracking", "git", "git")
        .await
        .expect("tracking reads")
        .expect("tracking exists");
    assert_eq!(entity.0.last_requested_at, 1_000);
    assert_eq!(entity.0.next_refresh_at, 1_010);

    store
        .record_target_activity("hosting", "github.com/example/hosting", now - 20, 1)
        .await
        .expect("active hosting records");
    store
        .record_target_activity("coverage", "github.com/example/coverage", now - 20, 1)
        .await
        .expect("active coverage records");

    let due = store.list_due_refreshes(now).await.expect("due refreshes query");
    assert_eq!(
        due.into_iter()
            .map(|target| (target.job_kind, target.target_key))
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            ("coverage".to_owned(), "github.com/example/coverage".to_owned()),
            ("hosting".to_owned(), "github.com/example/hosting".to_owned()),
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn github_quota_round_trips() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    store.update_github_quota(4321, 7_000).await.expect("quota writes");
    assert_eq!(store.read_github_quota().await.expect("quota reads"), Some((4321, 7_000)));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn queue_jobs_support_visibility_delete_and_poison_move() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let job = JobMessage {
        job_kind: "hosting".to_owned(),
        target_key: "github.com/example/repo".to_owned(),
        enqueued_at: 100,
    };

    store.enqueue_ondemand(&job).await.expect("job enqueues");
    let (mut message, decoded) = store.dequeue_ondemand(1, 30).await.expect("job dequeues").pop().expect("one job");
    assert_eq!(decoded.expect("job JSON parses"), job);
    message.pop_receipt = store
        .update_job_visibility("jobs-ondemand", &message, 60)
        .await
        .expect("visibility updates");
    assert_eq!(store.dequeue_ondemand(1, 1).await.expect("renewed visibility check").len(), 0);
    store.move_to_poison("jobs-ondemand", &message).await.expect("job moves to poison");
    let poisoned = azurite
        .queue()
        .dequeue("jobs-poison", 1, 30)
        .await
        .expect("poison queue dequeues")
        .pop()
        .expect("poisoned job");
    assert_eq!(
        serde_json::from_str::<JobMessage>(&poisoned.message_text).expect("poison JSON"),
        job
    );

    let store = azurite.store();
    store.enqueue_refresh(&job).await.expect("refresh job enqueues");
    let (refresh, decoded) = store
        .dequeue_refresh(1, 30)
        .await
        .expect("refresh job dequeues")
        .pop()
        .expect("refresh message");
    assert_eq!(decoded.expect("refresh JSON parses"), job);
    store.delete_job("jobs-refresh", &refresh).await.expect("refresh job deletes");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "Azurite subprocess integration is unsupported by Miri")]
async fn malformed_queue_message_is_preserved_and_moved_to_poison() {
    let azurite = Azurite::start();
    let store = azurite.store();
    store.ensure_schema().await.expect("schema exists");
    let malformed = "{\"job_kind\":";
    let valid = JobMessage {
        job_kind: "hosting".to_owned(),
        target_key: "github.com/example/repo".to_owned(),
        enqueued_at: 100,
    };
    azurite
        .queue()
        .enqueue("jobs-ondemand", malformed)
        .await
        .expect("malformed message enqueues");
    store.enqueue_ondemand(&valid).await.expect("valid message enqueues");

    let messages = store.dequeue_ondemand(2, 30).await.expect("messages dequeue");
    assert_eq!(messages.len(), 2);
    let mut malformed_message = None;
    let mut valid_message_count = 0;
    for (message, decoded) in messages {
        match decoded {
            Ok(job) => {
                assert_eq!(job, valid);
                valid_message_count += 1;
            }
            Err(_) => malformed_message = Some(message),
        }
    }
    assert_eq!(valid_message_count, 1);
    let malformed_message = malformed_message.expect("malformed message receipt is preserved");
    store
        .move_to_poison("jobs-ondemand", &malformed_message)
        .await
        .expect("malformed message moves to poison");

    let poisoned = azurite
        .queue()
        .dequeue("jobs-poison", 1, 30)
        .await
        .expect("poison queue dequeues")
        .pop()
        .expect("poison message");
    assert_eq!(poisoned.message_text, malformed);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ExampleArtifact {
    value: u32,
}

#[derive(Debug, Deserialize)]
struct TrackingEntity {
    #[serde(deserialize_with = "deserialize_number")]
    last_requested_at: i64,
    #[serde(deserialize_with = "deserialize_number")]
    next_refresh_at: i64,
}

fn deserialize_number<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        String(String),
        Integer(i64),
    }
    match Number::deserialize(deserializer)? {
        Number::String(value) => value.parse().map_err(serde::de::Error::custom),
        Number::Integer(value) => Ok(value),
    }
}
