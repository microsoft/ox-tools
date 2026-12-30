// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use cargo_aprz_backend::storage::{BlobClient, FactStore, QueueClient, StorageAuth, StorageEndpoints, StorageNames, TableClient};

pub const ACCOUNT: &str = "devstoreaccount1";
pub const KEY: &str = "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
const AZURITE_VERSION: &str = "3.35.0";

static SHARED_AZURITE: OnceLock<Result<StorageEndpoints, String>> = OnceLock::new();
static AZURITE_DAEMON: Mutex<Option<AzuriteDaemon>> = Mutex::new(None);
static TEST_COUNTER: Mutex<u64> = Mutex::new(0);

/// Owns one isolated namespace in the test binary's shared Azurite daemon.
#[derive(Debug)]
pub struct Azurite {
    pub endpoints: StorageEndpoints,
    pub names: StorageNames,
}

/// Keeps the sole Azurite child and its data directory alive for the test binary.
#[derive(Debug)]
struct AzuriteDaemon {
    child: Child,
    _location: tempfile::TempDir,
}

impl Azurite {
    /// Starts or reuses Azurite and allocates names unique to this test.
    pub fn start() -> Option<Self> {
        match SHARED_AZURITE.get_or_init(start_daemon) {
            Ok(endpoints) => {
                let suffix = {
                    let mut counter = TEST_COUNTER
                        .lock()
                        .expect("counter lock cannot be poisoned because increment cannot panic");
                    let counter_value = *counter;
                    let suffix = format!("p{:x}t{counter_value:x}", std::process::id());
                    *counter = counter.saturating_add(1);
                    suffix
                };
                let names = StorageNames::isolated(&suffix).expect("generated Azurite suffix is Azure-valid");
                Some(Self {
                    endpoints: endpoints.clone(),
                    names,
                })
            }
            Err(reason) if std::env::var("APRZ_REQUIRE_AZURITE").as_deref() == Ok("1") => {
                panic!("APRZ_REQUIRE_AZURITE=1 is set, but Azurite could not start: {reason}")
            }
            Err(reason) => {
                eprintln!("skipping Azurite test: {reason}");
                None
            }
        }
    }

    /// Returns the isolated Storage resource names for this test.
    #[must_use]
    pub fn names(&self) -> &StorageNames {
        &self.names
    }

    /// Opens the integration-test domain store.
    pub fn store(&self) -> FactStore {
        FactStore::with_names(
            self.endpoints.clone(),
            StorageAuth::shared_key(ACCOUNT, KEY).expect("valid Azurite key"),
            self.names.clone(),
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
            self.names.container(),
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

impl Drop for AzuriteDaemon {
    fn drop(&mut self) {
        _ = self.child.kill();
        _ = self.child.wait();
    }
}

fn start_daemon() -> Result<StorageEndpoints, String> {
    let location = tempfile::tempdir().map_err(|cause| format!("creating Azurite temporary directory: {cause}"))?;
    let azurite = cached_azurite()?;
    let (blob_listener, table_listener, queue_listener) = (
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|cause| format!("binding ephemeral Blob port: {cause}"))?,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|cause| format!("binding ephemeral Table port: {cause}"))?,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|cause| format!("binding ephemeral Queue port: {cause}"))?,
    );
    let blob_port = blob_listener
        .local_addr()
        .map_err(|cause| format!("reading Blob address: {cause}"))?
        .port();
    let table_port = table_listener
        .local_addr()
        .map_err(|cause| format!("reading Table address: {cause}"))?
        .port();
    let queue_port = queue_listener
        .local_addr()
        .map_err(|cause| format!("reading Queue address: {cause}"))?
        .port();
    drop((blob_listener, table_listener, queue_listener));

    let endpoints = StorageEndpoints::azurite(ACCOUNT, blob_port, table_port, queue_port)
        .map_err(|cause| format!("constructing Azurite endpoints: {cause}"))?;
    let location_text = location
        .path()
        .to_str()
        .ok_or_else(|| "Azurite temporary directory is not UTF-8".to_owned())?;
    let child = Command::new(if cfg!(windows) { "node.exe" } else { "node" })
        .arg(azurite)
        .args([
            "--location",
            location_text,
            "--blobPort",
            &blob_port.to_string(),
            "--tablePort",
            &table_port.to_string(),
            "--queuePort",
            &queue_port.to_string(),
            "--skipApiVersionCheck",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|cause| format!("starting Azurite: {cause}"))?;
    let mut daemon = AzuriteDaemon {
        child,
        _location: location,
    };
    let (ready, receiver) = mpsc::channel();
    for stream in [
        daemon.child.stdout.take().map(|stream| Box::new(stream) as Box<dyn Read + Send>),
        daemon.child.stderr.take().map(|stream| Box::new(stream) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        std::thread::spawn({
            let ready = ready.clone();
            move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    _ = ready.send(line);
                }
            }
        });
    }
    wait_for_azurite(&mut daemon.child, &receiver)?;
    *AZURITE_DAEMON
        .lock()
        .expect("daemon slot cannot be poisoned because assignment cannot panic") = Some(daemon);

    // SAFETY: the callback only accesses a valid static mutex and the stored
    // child remains owned exclusively by that slot until process exit.
    let registration = unsafe { atexit(cleanup_azurite) };
    if registration != 0 {
        drop(AZURITE_DAEMON.try_lock().expect("daemon slot is uncontended after startup").take());
        return Err("registering Azurite cleanup callback failed".to_owned());
    }
    Ok(endpoints)
}

fn cached_azurite() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("AZURITE_JS") {
        return Ok(PathBuf::from(path));
    }
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let cache_output = Command::new(npm)
        .args(["config", "get", "cache"])
        .output()
        .map_err(|cause| format!("querying npm cache: {cause}"))?;
    if !cache_output.status.success() {
        return Err(format!("npm cache query exited with {}", cache_output.status));
    }
    let cache = String::from_utf8(cache_output.stdout).map_err(|cause| format!("npm cache path is not UTF-8: {cause}"))?;
    let cache = PathBuf::from(cache.trim());
    if let Some(path) = find_cached_azurite(&cache) {
        return Ok(path);
    }
    let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
    let status = Command::new(npx)
        .args(["--yes", &format!("azurite@{AZURITE_VERSION}"), "--version"])
        .status()
        .map_err(|cause| format!("running npx to install Azurite: {cause}"))?;
    if !status.success() {
        return Err(format!("npx failed to install Azurite with {status}"));
    }
    find_cached_azurite(&cache).ok_or_else(|| "npx cache did not contain the Azurite entry point".to_owned())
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

fn wait_for_azurite(child: &mut Child, receiver: &mpsc::Receiver<String>) -> Result<(), String> {
    let mut output = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_mins(2);
    loop {
        if let Some(status) = child.try_wait().map_err(|cause| format!("reading Azurite status: {cause}"))? {
            return Err(format!("Azurite exited during startup with {status}: {}", output.join("\n")));
        }
        if let Ok(line) = receiver.recv_timeout(Duration::from_secs(1)) {
            output.push(line.clone());
            if line.contains("successfully listening") {
                let count = output.iter().filter(|line| line.contains("successfully listening")).count();
                if count >= 3 {
                    return Ok(());
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("Azurite did not report readiness: {}", output.join("\n")));
        }
    }
}

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> core::ffi::c_int;
}

extern "C" fn cleanup_azurite() {
    let Ok(mut daemon) = AZURITE_DAEMON.try_lock() else {
        return;
    };
    drop(daemon.take());
}
