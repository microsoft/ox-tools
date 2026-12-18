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
        executable_identity(
            fs::symlink_metadata(path).map(|metadata| metadata.file_type().is_file()),
            #[cfg_attr(coverage_nightly, coverage(off))]
            || {
                // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "This exact canonicalize syscall requires a host filesystem failure; executable_identity tests injected canonicalization errors without permission changes or races.")]
                Utf8PathBuf::from_path_buf(fs::canonicalize(path)?)
                    .map_err(|path| io::Error::other(format!("canonical executable path is not UTF-8: {}", path.display())))
            },
            #[cfg_attr(coverage_nightly, coverage(off))]
            || {
                let mut hash = blake3::Hasher::new();
                // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Opening and reading the native executable requires host filesystem failures; executable_identity tests injected digest errors without permission changes or races.")]
                let _ = hash.update_reader(fs::File::open(path)?)?;
                Ok(*hash.finalize().as_bytes())
            },
        )
    }

    fn read(&self, path: &Utf8Path) -> io::Result<Option<Vec<u8>>> {
        optional_file(fs::read(path))
    }

    fn write(&mut self, path: &Utf8Path, bytes: &[u8]) -> io::Result<()> {
        crate::exec::rustc_wrapper::publish_atomic(path, bytes)
    }

    fn remove(&mut self, path: &Utf8Path) -> io::Result<()> {
        optional_file(fs::remove_file(path)).map(|_| ())
    }
}

fn optional_file<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(cause) => Err(cause),
    }
}

fn executable_identity(
    regular: io::Result<bool>,
    canonical: impl FnOnce() -> io::Result<Utf8PathBuf>,
    digest: impl FnOnce() -> io::Result<[u8; 32]>,
) -> io::Result<Option<Identity>> {
    if optional_file(regular)? != Some(true) {
        return Ok(None);
    }
    Ok(Some(Identity {
        executable: canonical()?,
        digest: digest()?,
    }))
}

/// Invalidates rebuilt artifacts even when Cargo later fails on another target.
pub(crate) fn invalidate_rebuilt(stdout: &str, target: &Utf8Path) -> crate::Result<()> {
    with_store(|store| {
        invalidate(stdout, &target.join(".cargo-gamma-test-provenance"), store)
            .map_err(|cause| error!("could not invalidate test executable provenance in `{target}`").caused_by(cause))
    })
}

fn with_store<T>(run: impl FnOnce(&mut dyn Store) -> T) -> T {
    #[cfg(test)]
    let mut scripted = tests::STORE.with_borrow_mut(Option::take);
    #[cfg(test)]
    if let Some(store) = scripted.as_mut() {
        let result = run(&mut **store);
        tests::STORE.with_borrow_mut(|slot| *slot = scripted);
        return result;
    }
    run(&mut NativeStore)
}

fn invalidate(stdout: &str, directory: &Utf8Path, store: &mut (impl Store + ?Sized)) -> io::Result<()> {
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
    with_store(|store| inventory_with(stdout, root, captures, target, store))
}

fn inventory_with(
    stdout: &str,
    root: &Utf8Path,
    captures: Option<&Utf8Path>,
    target: &Utf8Path,
    store: &mut (impl Store + ?Sized),
) -> crate::Result<Vec<TestBinary>> {
    let mut binaries = test_binaries_with_linkage(stdout, root, captures);
    refresh(stdout, root, &target.join(".cargo-gamma-test-provenance"), &mut binaries, store)
        .map(|()| binaries)
        .map_err(|cause| error!("could not retain test executable provenance in `{target}`").caused_by(cause))
}

fn refresh(
    stdout: &str,
    root: &Utf8Path,
    directory: &Utf8Path,
    binaries: &mut [TestBinary],
    store: &mut (impl Store + ?Sized),
) -> io::Result<()> {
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

fn reconcile(
    binary: &mut TestBinary,
    source: &Utf8Path,
    fresh: bool,
    directory: &Utf8Path,
    store: &mut (impl Store + ?Sized),
) -> io::Result<()> {
    let path = entry_path(directory, &binary.path);
    // Invalidate before any fallible read/hash: even a failed rebuild cannot leave old proof usable.
    if !fresh {
        store.remove(&path)?;
    }
    let Some(identity) = store.identity(&binary.path)? else {
        return store.remove(&path);
    };
    if fresh && let Some(bytes) = store.read(&path)? {
        if let Ok(proof) = serde_json::from_slice::<Proof>(&bytes)
            && proof.version == 1
            && proof.identity == identity
            && proof.source == source
        {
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
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Proof derives Serialize over UTF-8 paths, integers, byte arrays, string sets and optional booleans; Vec serialization has no fallible writer or custom serializer.")]
    let bytes = serde_json::to_vec(&proof).map_err(io::Error::other)?;
    store.write(&path, &bytes)
}

fn entry_path(directory: &Utf8Path, executable: &Utf8Path) -> Utf8PathBuf {
    directory.join(blake3::hash(executable.as_str().as_bytes()).to_hex().as_str())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        pub(super) static STORE: std::cell::RefCell<Option<Box<dyn Store>>> = const { std::cell::RefCell::new(None) };
    }

    fn with_memory_store<T>(store: MemoryStore, run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                STORE.with_borrow_mut(|slot| *slot = None);
            }
        }
        STORE.with_borrow_mut(|slot| {
            assert!(slot.is_none(), "provenance store scripts must not nest");
            *slot = Some(Box::new(store));
        });
        let _reset = Reset;
        run()
    }

    pub(crate) fn with_store_failure<T>(operation: &'static str, run: impl FnOnce() -> T) -> T {
        let mut store = store();
        store.failure = Some(operation);
        with_memory_store(store, run)
    }

    #[derive(Default)]
    struct MemoryStore {
        identity: Option<Identity>,
        records: crate::HashMap<Utf8PathBuf, Vec<u8>>,
        failure: Option<&'static str>,
        directory: Option<Utf8PathBuf>,
    }

    impl Store for MemoryStore {
        fn identity(&self, _path: &Utf8Path) -> io::Result<Option<Identity>> {
            self.check("identity")?;
            Ok(self.identity.clone())
        }

        fn read(&self, path: &Utf8Path) -> io::Result<Option<Vec<u8>>> {
            self.check_directory(path);
            self.check("read")?;
            Ok(self.records.get(path).cloned())
        }

        fn write(&mut self, path: &Utf8Path, bytes: &[u8]) -> io::Result<()> {
            self.check_directory(path);
            self.check("write")?;
            let _ = self.records.insert(path.to_owned(), bytes.to_owned());
            Ok(())
        }

        fn remove(&mut self, path: &Utf8Path) -> io::Result<()> {
            self.check_directory(path);
            self.check("remove")?;
            let _ = self.records.remove(path);
            Ok(())
        }
    }

    impl MemoryStore {
        fn check_directory(&self, path: &Utf8Path) {
            if let Some(directory) = &self.directory {
                assert_eq!(path.parent(), Some(directory.as_path()));
            }
        }

        fn check(&self, operation: &'static str) -> io::Result<()> {
            if self.failure == Some(operation) {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, operation))
            } else {
                Ok(())
            }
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
            &format!(
                "Cargo progress, not an artifact\n{{\"reason\":\"build-finished\"}}\n{{\"executable\":\"target/test-bin\"}}\n{stdout}"
            ),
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
        for change in [
            "bytes",
            "canonical path",
            "source",
            "schema",
            "changed schema",
            "truncated",
            "not a regular file",
        ] {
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
                "changed schema" => *store.records.values_mut().next().unwrap() = br#"{"version":2}"#.to_vec(),
                "truncated" => *store.records.values_mut().next().unwrap() = b"{truncated".to_vec(),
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
    fn current_compiler_proof_takes_precedence_while_matching_linkage_can_be_reused() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let directory = Utf8Path::new("target/proof");
        for (libtest, linkage) in [
            (Some(true), None),
            (Some(true), Some(crate::HashSet::default())),
            (Some(false), None),
            (None, Some(crate::HashSet::default())),
        ] {
            let mut store = store();
            reconcile(&mut captured(), source, false, directory, &mut store).unwrap();
            let mut current = uncaptured();
            current.libtest = libtest;
            current.linked_sources.clone_from(&linkage);
            reconcile(&mut current, source, true, directory, &mut store).unwrap();
            let expected_libtest = libtest.or(Some(true));
            assert_eq!(current.libtest, expected_libtest);
            let expected = if expected_libtest == Some(true) && linkage.is_none() {
                captured().linked_sources
            } else {
                linkage
            };
            assert_eq!(current.linked_sources, expected);
            let mut warm = uncaptured();
            reconcile(&mut warm, source, true, directory, &mut store).unwrap();
            assert_eq!(warm.libtest, expected_libtest);
        }
    }

    #[test]
    fn missing_files_decline_identity_but_other_filesystem_failures_propagate() {
        let canonical = || Ok(Utf8PathBuf::from("canonical/test-bin"));
        let digest = || Ok([42; 32]);
        for regular in [Ok(false), Err(io::Error::from(io::ErrorKind::NotFound))] {
            assert_eq!(
                executable_identity(
                    regular,
                    || panic!("nonregular or missing executable must not be canonicalized"),
                    || panic!("nonregular or missing executable must not be hashed"),
                )
                .unwrap(),
                None
            );
        }
        assert_eq!(
            executable_identity(Ok(true), canonical, digest).unwrap(),
            Some(Identity {
                executable: "canonical/test-bin".into(),
                digest: [42; 32],
            })
        );
        for operation in ["metadata", "canonical", "digest"] {
            let failure = || Err(io::Error::new(io::ErrorKind::PermissionDenied, operation));
            let error = executable_identity(
                if operation == "metadata" { failure() } else { Ok(true) },
                || {
                    if operation == "canonical" {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, operation))
                    } else {
                        canonical()
                    }
                },
                || {
                    if operation == "digest" {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, operation))
                    } else {
                        digest()
                    }
                },
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), operation);
        }
        assert_eq!(optional_file(Ok(b"record".to_vec())).unwrap(), Some(b"record".to_vec()));
        assert_eq!(optional_file::<Vec<u8>>(Err(io::ErrorKind::NotFound.into())).unwrap(), None);
        let error = optional_file::<Vec<u8>>(Err(io::Error::new(io::ErrorKind::PermissionDenied, "record read"))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "record read");
        assert_eq!(optional_file(Ok(())).unwrap(), Some(()));
        assert_eq!(optional_file::<()>(Err(io::ErrorKind::NotFound.into())).unwrap(), None);
        let error = optional_file::<()>(Err(io::Error::new(io::ErrorKind::PermissionDenied, "record remove"))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "record remove");
    }

    #[test]
    fn provenance_store_errors_abort_reconciliation_and_rebuild_invalidation() {
        let source = Utf8Path::new("workspace/src/lib.rs");
        let directory = Utf8Path::new("target/proof");
        for operation in ["identity", "read", "write", "remove"] {
            let mut store = store();
            store.failure = Some(operation);
            let error = reconcile(&mut uncaptured(), source, operation != "remove", directory, &mut store).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(error.to_string(), operation);
        }
        let mut corrupt_store = store();
        reconcile(&mut captured(), source, false, directory, &mut corrupt_store).unwrap();
        *corrupt_store.records.values_mut().next().unwrap() = b"{truncated".to_vec();
        corrupt_store.failure = Some("remove");
        let error = reconcile(&mut uncaptured(), source, true, directory, &mut corrupt_store).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "remove");
        let mut inventory_store = store();
        inventory_store.failure = Some("identity");
        let stdout = serde_json::json!({
            "reason": "compiler-artifact", "profile": {"test": true},
            "executable": "target/test-bin", "target": {"src_path": "src/lib.rs"}, "fresh": true,
        })
        .to_string();
        let error = inventory_with(
            &stdout,
            Utf8Path::new("workspace"),
            None,
            Utf8Path::new("target"),
            &mut inventory_store,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "could not retain test executable provenance in `target`: identity"
        );
        let cause = std::error::Error::source(&error).unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(cause.to_string(), "identity");
        let mut store = store();
        store.failure = Some("remove");
        let error = invalidate(
            r#"{"reason":"compiler-artifact","executable":"target/test-bin","fresh":false}"#,
            directory,
            &mut store,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "remove");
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
        let retained = store.records.clone();
        invalidate(
            concat!(
                "{\"reason\":\"build-finished\"}\n",
                "{\"reason\":\"build-finished\",\"executable\":\"target/test-bin\",\"fresh\":false}\n",
                "{\"reason\":\"compiler-artifact\",\"executable\":\"target/test-bin\",\"fresh\":true}\n",
                "{\"reason\":\"compiler-artifact\",\"fresh\":false}",
            ),
            directory,
            &mut store,
        )
        .unwrap();
        assert_eq!(store.records, retained);
        let stdout = serde_json::json!({
            "reason": "compiler-artifact", "executable": "target/test-bin", "fresh": false,
        })
        .to_string();
        let stdout = format!("Cargo progress, not an artifact\n{stdout}");
        invalidate(&stdout, directory, &mut store).unwrap();
        let mut binary = uncaptured();
        reconcile(&mut binary, source, true, directory, &mut store).unwrap();
        assert_eq!(binary.libtest, None);
        assert_eq!(binary.linked_sources, None);
    }

    #[test]
    fn public_inventory_and_invalidation_share_the_private_target_namespace() {
        let directory = Utf8Path::new("target/.cargo-gamma-test-provenance");
        let mut store = store();
        store.directory = Some(directory.to_owned());
        reconcile(&mut captured(), Utf8Path::new("workspace/src/lib.rs"), false, directory, &mut store).unwrap();
        let stdout = serde_json::json!({
            "reason": "compiler-artifact", "profile": {"test": true},
            "executable": "target/test-bin", "target": {"src_path": "src/lib.rs"}, "fresh": true,
        });
        with_memory_store(store, || {
            let binaries = inventory(&stdout.to_string(), Utf8Path::new("workspace"), None, Utf8Path::new("target")).unwrap();
            assert_eq!(binaries.len(), 1);
            assert_eq!(binaries[0].libtest, Some(true));
            let mut rebuilt = stdout.clone();
            rebuilt["fresh"] = false.into();
            invalidate_rebuilt(&rebuilt.to_string(), Utf8Path::new("target")).unwrap();
            let binaries = inventory(&stdout.to_string(), Utf8Path::new("workspace"), None, Utf8Path::new("target")).unwrap();
            assert_eq!(binaries.len(), 1);
            assert_eq!(binaries[0].libtest, None);
            assert_eq!(binaries[0].linked_sources, None);
        });
    }

    #[cfg(all(feature = "system-tests", not(miri)))]
    #[test]
    fn native_store_atomically_publishes_fingerprints_and_removes_its_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(directory.path().join("proof-record")).unwrap();
        let mut store = NativeStore;
        assert_eq!(store.read(&path).unwrap(), None);
        store.write(&path, b"record bytes").unwrap();
        assert_eq!(store.read(&path).unwrap(), Some(b"record bytes".to_vec()));
        assert_eq!(
            store.identity(&path).unwrap(),
            Some(Identity {
                executable: Utf8PathBuf::from_path_buf(fs::canonicalize(&path).unwrap()).unwrap(),
                digest: *blake3::hash(b"record bytes").as_bytes(),
            })
        );
        store.remove(&path).unwrap();
        assert_eq!(store.read(&path).unwrap(), None);
        assert_eq!(store.identity(&path).unwrap(), None);
        store.remove(&path).unwrap();
    }
}
