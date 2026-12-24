// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use cargo_aprz_backend::storage::{BlobClient, FactStore, QueueClient, StorageAuth, StorageEndpoints, TableClient};

pub const ACCOUNT: &str = "devstoreaccount1";
pub const KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
const AZURITE_VERSION: &str = "3.35.0";

/// Owns one isolated Azurite process and its storage location.
pub struct Azurite {
    child: Child,
    _location: tempfile::TempDir,
    pub endpoints: StorageEndpoints,
}

impl Azurite {
    /// Starts Azurite on reserved local service ports.
    pub fn start() -> Self {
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

    /// Opens the integration-test domain store.
    pub fn store(&self) -> FactStore {
        FactStore::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
            "aprz-integration",
        )
    }

    /// Opens the integration-test Table adapter.
    pub fn table(&self) -> TableClient {
        TableClient::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
        )
    }

    /// Opens the integration-test Blob adapter.
    pub fn blob(&self) -> BlobClient {
        BlobClient::new(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
            "aprz-integration",
        )
    }

    /// Opens the integration-test Queue adapter.
    pub fn queue(&self) -> QueueClient {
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
        if let Ok(line) = receiver.recv_timeout(Duration::from_secs(1)) {
            output.push(line.clone());
            if line.contains("successfully listening") {
                let count = output.iter().filter(|line| line.contains("successfully listening")).count();
                if count >= 3 {
                    return;
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Azurite did not report readiness: {}",
            output.join("\n")
        );
    }
}
