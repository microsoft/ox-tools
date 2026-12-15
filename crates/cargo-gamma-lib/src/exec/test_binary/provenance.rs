// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Executable-bound compiler proof for Cargo artifacts reused across build sequences.

use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{TestBinary, absolute_source, test_binaries_with_linkage};
use crate::error::error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    executable: Utf8PathBuf,
    digest: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
struct Proof {
    version: u32,
    identity: Identity,
    source: Utf8PathBuf,
    linked_sources: Option<crate::HashSet<Utf8PathBuf>>,
    libtest: Option<bool>,
}

trait Store {
    fn identity(&self, path: &Utf8Path) -> io::Result<Option<Identity>>;
    fn read(&self, path: &Utf8Path) -> io::Result<Option<Vec<u8>>>;
    fn write(&mut self, path: &Utf8Path, bytes: &[u8]) -> io::Result<()>;
    fn remove(&mut self, path: &Utf8Path) -> io::Result<()>;
}

struct NativeStore;

impl Store for NativeStore {
    fn identity(&self, path: &Utf8Path) -> io::Result<Option<Identity>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(cause) => return Err(cause),
        };
        if !metadata.file_type().is_file() {
            return Ok(None);
        }
        let executable = Utf8PathBuf::from_path_buf(fs::canonicalize(path)?)
            .map_err(|path| io::Error::other(format!("canonical executable path is not UTF-8: {}", path.display())))?;
        let mut hash = blake3::Hasher::new();
        let _ = hash.update_reader(fs::File::open(path)?)?;
        Ok(Some(Identity {
            executable,
            digest: *hash.finalize().as_bytes(),
        }))
    }

    fn read(&self, path: &Utf8Path) -> io::Result<Option<Vec<u8>>> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(cause) => Err(cause),
        }
    }

    fn write(&mut self, path: &Utf8Path, bytes: &[u8]) -> io::Result<()> {
        crate::exec::rustc_wrapper::publish_atomic(path, bytes)
    }

    fn remove(&mut self, path: &Utf8Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(cause) => Err(cause),
        }
    }
}

/// Invalidates rebuilt artifacts even when Cargo later fails on another target.
pub(crate) fn invalidate_rebuilt(stdout: &str, target: &Utf8Path) -> crate::Result<()> {
    invalidate(stdout, &target.join(".cargo-gamma-test-provenance"), &mut NativeStore)
        .map_err(|cause| error!("could not invalidate test executable provenance in `{target}`").caused_by(cause))
}

fn invalidate(stdout: &str, directory: &Utf8Path, store: &mut impl Store) -> io::Result<()> {
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if message.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
            && message.get("fresh").and_then(Value::as_bool) != Some(true)
            && let Some(path) = message.get("executable").and_then(Value::as_str)
        {
            store.remove(&entry_path(directory, Utf8Path::new(path)))?;
        }
    }
    Ok(())
}

/// Attaches proof only to the same executable bytes and target source.
pub(crate) fn inventory(stdout: &str, root: &Utf8Path, captures: Option<&Utf8Path>, target: &Utf8Path) -> crate::Result<Vec<TestBinary>> {
    let mut binaries = test_binaries_with_linkage(stdout, root, captures);
    refresh(
        stdout,
        root,
        &target.join(".cargo-gamma-test-provenance"),
        &mut binaries,
        &mut NativeStore,
    )
    .map_err(|cause| error!("could not retain test executable provenance in `{target}`").caused_by(cause))?;
    Ok(binaries)
}

fn refresh(stdout: &str, root: &Utf8Path, directory: &Utf8Path, binaries: &mut [TestBinary], store: &mut impl Store) -> io::Result<()> {
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(binary) = message
            .get("executable")
            .and_then(Value::as_str)
            .and_then(|path| binaries.iter_mut().find(|binary| binary.path == path))
        else {
            continue;
        };
        let Some(source) = message
            .get("target")
            .and_then(|target| target.get("src_path"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let fresh = message.get("fresh").and_then(Value::as_bool) == Some(true);
        reconcile(binary, &absolute_source(Utf8Path::new(source), root), fresh, directory, store)?;
    }
    Ok(())
}

fn reconcile(binary: &mut TestBinary, source: &Utf8Path, fresh: bool, directory: &Utf8Path, store: &mut impl Store) -> io::Result<()> {
    let path = entry_path(directory, &binary.path);
    // Invalidate before any fallible read/hash: even a failed rebuild cannot leave old proof usable.
    if !fresh {
        store.remove(&path)?;
    }
    let Some(identity) = store.identity(&binary.path)? else {
        return store.remove(&path);
    };
    if fresh && let Some(bytes) = store.read(&path)? {
        let proof: Proof = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if proof.version == 1 && proof.identity == identity && proof.source == source {
            // Current-sequence compiler evidence takes precedence over an older artifact record.
            if binary.libtest.is_none() {
                binary.libtest = proof.libtest;
                if binary.linked_sources.is_none() {
                    binary.linked_sources = proof.linked_sources;
                }
                return Ok(());
            }
            if binary.libtest == proof.libtest {
                if binary.linked_sources.is_none() {
                    binary.linked_sources = proof.linked_sources;
                }
                return Ok(());
            }
        }
        store.remove(&path)?;
    }
    let proof = Proof {
        version: 1,
        identity,
        source: source.to_owned(),
        linked_sources: binary.linked_sources.clone(),
        libtest: binary.libtest,
    };
    let bytes = serde_json::to_vec(&proof).map_err(io::Error::other)?;
    store.write(&path, &bytes)
}

fn entry_path(directory: &Utf8Path, executable: &Utf8Path) -> Utf8PathBuf {
    directory.join(blake3::hash(executable.as_str().as_bytes()).to_hex().as_str())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryStore {
        identity: Option<Identity>,
        records: crate::HashMap<Utf8PathBuf, Vec<u8>>,
    }

    impl Store for MemoryStore {
        fn identity(&self, _path: &Utf8Path) -> io::Result<Option<Identity>> {
            Ok(self.identity.clone())
        }

        fn read(&self, path: &Utf8Path) -> io::Result<Option<Vec<u8>>> {
            Ok(self.records.get(path).cloned())
        }

        fn write(&mut self, path: &Utf8Path, bytes: &[u8]) -> io::Result<()> {
            let _ = self.records.insert(path.to_owned(), bytes.to_owned());
            Ok(())
        }

        fn remove(&mut self, path: &Utf8Path) -> io::Result<()> {
            let _ = self.records.remove(path);
            Ok(())
        }
    }

    fn store() -> MemoryStore {
        MemoryStore {
            identity: Some(Identity {
                executable: "canonical/test-bin".into(),
                digest: *blake3::hash(b"original executable bytes").as_bytes(),
            }),
            ..MemoryStore::default()
        }
    }

    fn captured() -> TestBinary {
        let mut binary = crate::testing::test_binary("target/test-bin");
        binary.libtest = Some(true);
        binary.linked_sources = Some(crate::HashSet::from_iter(["src/lib.rs".into()]));
        binary
    }

    fn uncaptured() -> TestBinary {
        let mut binary = captured();
        binary.libtest = None;
        binary.linked_sources = None;
        binary
    }

    #[test]
    fn warm_fresh_artifact_recovers_harness_and_linkage_after_raw_captures_are_reset() {
        let mut store = store();
        let source = Utf8Path::new("workspace/src/lib.rs");
        let directory = Utf8Path::new("target/proof");
        reconcile(&mut captured(), source, false, directory, &mut store).unwrap();
        let mut binary = uncaptured();
        let stdout = serde_json::json!({
            "reason": "compiler-artifact", "profile": {"test": true},
            "executable": binary.path, "target": {"src_path": "src/lib.rs"}, "fresh": true,
        })
        .to_string();
        refresh(
            &stdout,
            Utf8Path::new("workspace"),
            directory,
            core::slice::from_mut(&mut binary),
            &mut store,
        )
        .unwrap();
        assert_eq!(binary.libtest, Some(true));
        assert_eq!(binary.linked_sources, Some(crate::HashSet::from_iter(["src/lib.rs".into()])));
    }

    #[test]
    fn stale_bytes_paths_sources_and_versions_never_restore_proof() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let directory = Utf8Path::new("target/proof");
        for change in ["bytes", "canonical path", "source", "schema", "not a regular file"] {
            let mut store = store();
            reconcile(&mut captured(), source, false, directory, &mut store).unwrap();
            let mut actual_source = source;
            match change {
                "bytes" => store.identity.as_mut().unwrap().digest = *blake3::hash(b"edited executable bytes").as_bytes(),
                "canonical path" => store.identity.as_mut().unwrap().executable = "other/test-bin".into(),
                "source" => actual_source = Utf8Path::new("workspace/src/other.rs"),
                "schema" => {
                    let bytes = store.records.values_mut().next().unwrap();
                    let mut proof: Proof = serde_json::from_slice(bytes).unwrap();
                    proof.version = 2;
                    *bytes = serde_json::to_vec(&proof).unwrap();
                }
                "not a regular file" => store.identity = None,
                _ => panic!("every change is explicitly scripted"),
            }
            let mut binary = uncaptured();
            reconcile(&mut binary, actual_source, true, directory, &mut store).unwrap();
            assert_eq!(binary.libtest, None, "{change}");
            assert_eq!(binary.linked_sources, None, "{change}");
        }
    }

    #[test]
    fn rebuilt_custom_or_unproven_artifact_replaces_old_proof_even_when_bytes_match() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let directory = Utf8Path::new("target/proof");
        for libtest in [Some(false), None] {
            let mut store = store();
            reconcile(&mut captured(), source, false, directory, &mut store).unwrap();
            let mut rebuilt = uncaptured();
            rebuilt.libtest = libtest;
            reconcile(&mut rebuilt, source, false, directory, &mut store).unwrap();
            let mut warm = uncaptured();
            reconcile(&mut warm, source, true, directory, &mut store).unwrap();
            assert_eq!(warm.libtest, libtest);
            assert_eq!(warm.linked_sources, None);
        }
    }

    #[test]
    fn failed_build_artifacts_invalidate_old_proof_before_a_later_fresh_result() {
        let mut store = store();
        let source = Utf8Path::new("workspace/src/lib.rs");
        let directory = Utf8Path::new("target/proof");
        reconcile(&mut captured(), source, false, directory, &mut store).unwrap();
        let stdout = serde_json::json!({
            "reason": "compiler-artifact", "executable": "target/test-bin", "fresh": false,
        })
        .to_string();
        invalidate(&stdout, directory, &mut store).unwrap();
        let mut binary = uncaptured();
        reconcile(&mut binary, source, true, directory, &mut store).unwrap();
        assert_eq!(binary.libtest, None);
        assert_eq!(binary.linked_sources, None);
    }
}
