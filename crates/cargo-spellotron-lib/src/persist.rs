// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;

use camino::{Utf8Path, Utf8PathBuf};
use sha2::{Digest as _, Sha256};

use crate::host::Host;
use crate::install::hex;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
static REAL_OPERATIONS: RealOperations = RealOperations;

// The staged file is synced before the platform's atomic replacement (renameat + dir fsync on Unix,
// MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH) on Windows). Permissions are copied portably;
// ownership, ACLs, extended attributes, and crash durability beyond what the storage honors are
// not guaranteed.

/// How writers persist files, and where they take the locks that keep them from interleaving.
///
/// Every writer that persists the same destination must take its lock from the same directory, or
/// they do not exclude one another. The directory is the host's choice, so a test keeps its locks
/// in a directory it owns rather than in the user's cache.
#[derive(Debug, Clone)]
pub(crate) struct Persistence {
    /// The directory beneath which locks are kept, in `spellotron/locks`; `None` uses a private
    /// namespace in the system temporary directory.
    locks: Option<PathBuf>,

    /// Keeps a test's own lock directory alive for as long as any copy of this persistence.
    #[cfg(test)]
    #[expect(dead_code, reason = "held only so the directory outlives every copy; never read")]
    owned: Option<std::sync::Arc<tempfile::TempDir>>,
}

impl Persistence {
    /// Persistence keeping its locks beneath `locks`.
    pub(crate) const fn new(locks: Option<PathBuf>) -> Self {
        Self {
            locks,
            #[cfg(test)]
            owned: None,
        }
    }

    /// Persistence keeping its locks in a directory of its own, removed when the last copy is
    /// dropped, so a test neither shares locks with the user's runs nor with other tests.
    #[cfg(test)]
    pub(crate) fn owned() -> Self {
        let directory = tempfile::TempDir::new().expect("tests need a writable temporary directory for their locks");
        Self {
            locks: Some(directory.path().to_path_buf()),
            owned: Some(std::sync::Arc::new(directory)),
        }
    }

    /// Persistence keeping its locks where `host` says.
    pub(crate) fn for_host(host: &dyn Host) -> Self {
        Self::new(host.lock_directory())
    }

    pub(crate) fn replace(&self, path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
        replace_with(self, path, contents, &REAL_OPERATIONS)
    }

    /// Replaces `path` with whatever `write` streams into the staged file, so a large document
    /// need not be held in memory first.
    pub(crate) fn replace_streaming(&self, path: &Utf8Path, write: &mut dyn FnMut(&mut File) -> io::Result<()>) -> io::Result<()> {
        let lock = lock_using(self, path, &REAL_OPERATIONS)?;
        replace_using_locked(&lock, write, &mut || Ok(()), &REAL_OPERATIONS)
    }

    pub(crate) fn create(&self, path: &Utf8Path, contents: &[u8]) -> io::Result<()> {
        create_using(self, path, |file| file.write_all(contents), || Ok(()), &REAL_OPERATIONS)
    }

    /// Replaces `path` only when it still contains `expected`.
    ///
    /// Every spellotron writer takes the same persistent external lock, so comparison and
    /// replacement are indivisible with respect to other spellotron processes. No portable
    /// filesystem API offers a pathname compare-and-swap: a process that ignores the advisory lock
    /// can still change the path in the few instructions between the final read and the atomic
    /// replacement. The comparison is therefore performed at the latest possible point, after the
    /// replacement file is durable and immediately before the platform's atomic replace operation.
    pub(crate) fn replace_if_unchanged(&self, path: &Utf8Path, expected: &[u8], contents: &[u8]) -> io::Result<bool> {
        replace_if_unchanged_using(self, path, expected, contents, || Ok(()), &REAL_OPERATIONS)
    }

    pub(crate) fn lock(&self, path: &Utf8Path) -> io::Result<DestinationLock> {
        lock_using(self, path, &REAL_OPERATIONS)
    }

    /// [`Self::lock`], with a hook run once the lock path is resolved and before the lock is
    /// awaited, so a test can hold a contender there without it touching the destination.
    #[cfg(test)]
    pub(crate) fn lock_after_resolving(&self, path: &Utf8Path, resolved: impl FnOnce()) -> io::Result<DestinationLock> {
        lock_after_resolving_using(self, path, resolved, &REAL_OPERATIONS)
    }

    /// Whether another handle currently holds the destination lock for `path`.
    #[cfg(test)]
    pub(crate) fn is_locked(&self, path: &Utf8Path) -> io::Result<bool> {
        let file = REAL_OPERATIONS.open_lock(&self.lock_path(path)?)?;
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(fs::TryLockError::WouldBlock) => Ok(true),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }

    /// A stable lock outside the destination tree, keyed by the destination's canonical identity.
    ///
    /// Lock files remain in this process-wide directory so that dropping one lock can never let a
    /// contender create and lock a different inode at the same name. Repository trees therefore
    /// stay clean while processes running as the same Unix user converge on one advisory lock per
    /// destination. Private namespaces intentionally do not claim to coordinate distinct Unix
    /// users.
    fn lock_path(&self, path: &Utf8Path) -> io::Result<PathBuf> {
        let identity = destination_identity(path)?;
        lock_path_from(&identity, self.locks.clone(), std::env::temp_dir)
    }
}

fn replace_with(persistence: &Persistence, path: &Utf8Path, contents: &[u8], operations: &dyn PersistenceOperations) -> io::Result<()> {
    let lock = lock_using(persistence, path, operations)?;
    replace_using_locked(&lock, &mut |file| file.write_all(contents), &mut || Ok(()), operations)
}

#[cfg(test)]
fn replace_using<W, C>(
    persistence: &Persistence,
    path: &Utf8Path,
    mut write: W,
    mut before_commit: C,
    operations: &dyn PersistenceOperations,
) -> io::Result<()>
where
    W: FnMut(&mut File) -> io::Result<()>,
    C: FnMut() -> io::Result<()>,
{
    let lock = lock_using(persistence, path, operations)?;
    replace_using_locked(&lock, &mut write, &mut before_commit, operations)
}

fn replace_using_locked(
    lock: &DestinationLock,
    write: &mut dyn FnMut(&mut File) -> io::Result<()>,
    before_commit: &mut dyn FnMut() -> io::Result<()>,
    operations: &dyn PersistenceOperations,
) -> io::Result<()> {
    let path = &lock.path;
    let (temporary, mut file) = temporary(path)?;
    let cleanup = Cleanup(temporary.clone());

    write(&mut file)?;
    preserve_permissions(path, &file)?;
    durable(&mut file, operations)?;
    drop(file);
    before_commit()?;
    operations.atomic_replace(temporary.as_std_path(), path.as_std_path())?;
    drop(cleanup);

    Ok(())
}

fn replace_if_unchanged_using<C>(
    persistence: &Persistence,
    path: &Utf8Path,
    expected: &[u8],
    contents: &[u8],
    mut before_revalidate: C,
    operations: &dyn PersistenceOperations,
) -> io::Result<bool>
where
    C: FnMut() -> io::Result<()>,
{
    let lock = lock_using(persistence, path, operations)?;
    match replace_matching_locked(&lock, expected, contents, &mut before_revalidate, operations)? {
        Commit::Written => Ok(true),
        Commit::Changed => Ok(false),
        Commit::RenameFailed(error) => Err(error),
    }
}

fn replace_matching_locked(
    lock: &DestinationLock,
    expected: &[u8],
    contents: &[u8],
    before_revalidate: &mut dyn FnMut() -> io::Result<()>,
    operations: &dyn PersistenceOperations,
) -> io::Result<Commit> {
    let path = &lock.path;
    let (temporary, mut file) = temporary(path)?;
    let cleanup = Cleanup(temporary.clone());

    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Writing to the freshly created staged file fails only for OS storage errors such as a full disk or a failing device.")]
    file.write_all(contents)?;
    preserve_permissions(path, &file)?;
    durable(&mut file, operations)?;
    drop(file);

    before_revalidate()?;
    if fs::read(path)? != expected {
        return Ok(Commit::Changed);
    }

    let result = operations.atomic_replace(temporary.as_std_path(), path.as_std_path());
    drop(cleanup);

    Ok(match result {
        Ok(()) => Commit::Written,
        Err(error) => Commit::RenameFailed(error),
    })
}

fn create_using<W, C>(
    persistence: &Persistence,
    path: &Utf8Path,
    mut write: W,
    mut before_commit: C,
    operations: &dyn PersistenceOperations,
) -> io::Result<()>
where
    W: FnMut(&mut File) -> io::Result<()>,
    C: FnMut() -> io::Result<()>,
{
    let lock = lock_using(persistence, path, operations)?;
    create_using_locked(&lock, &mut write, &mut before_commit, operations)
}

fn create_using_locked(
    lock: &DestinationLock,
    write: &mut dyn FnMut(&mut File) -> io::Result<()>,
    before_commit: &mut dyn FnMut() -> io::Result<()>,
    operations: &dyn PersistenceOperations,
) -> io::Result<()> {
    let path = &lock.path;
    let (temporary, mut file) = temporary(path)?;
    let cleanup = Cleanup(temporary.clone());

    write(&mut file)?;
    durable(&mut file, operations)?;
    drop(file);
    before_commit()?;

    operations.atomic_create(temporary.as_std_path(), path.as_std_path())?;
    drop(cleanup);

    Ok(())
}

#[derive(Debug)]
pub(crate) struct DestinationLock {
    path: Utf8PathBuf,
    _file: File,
}

#[derive(Debug)]
pub(crate) enum Commit {
    Written,
    Changed,
    RenameFailed(io::Error),
}

impl DestinationLock {
    pub(crate) fn path(&self) -> &Utf8Path {
        &self.path
    }

    pub(crate) fn create(&self, contents: &[u8]) -> io::Result<()> {
        create_using_locked(self, &mut |file| file.write_all(contents), &mut || Ok(()), &REAL_OPERATIONS)
    }

    pub(crate) fn replace_matching(&self, expected: &[u8], contents: &[u8]) -> io::Result<Commit> {
        replace_matching_locked(self, expected, contents, &mut || Ok(()), &REAL_OPERATIONS)
    }

    pub(crate) fn replace(&self, contents: &[u8]) -> io::Result<()> {
        replace_using_locked(self, &mut |file| file.write_all(contents), &mut || Ok(()), &REAL_OPERATIONS)
    }
}

fn lock_using(persistence: &Persistence, path: &Utf8Path, operations: &dyn PersistenceOperations) -> io::Result<DestinationLock> {
    lock_after_resolving_using(persistence, path, || {}, operations)
}

/// [`lock_using`], with a hook run once the lock path is resolved and before the lock is awaited.
fn lock_after_resolving_using(
    persistence: &Persistence,
    path: &Utf8Path,
    resolved: impl FnOnce(),
    operations: &dyn PersistenceOperations,
) -> io::Result<DestinationLock> {
    let lock_path = persistence.lock_path(path)?;
    // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Production passes a no-op hook. The only real hook signals a test coordinator that holds the lock until it hears it, so a deleted call deadlocks the test instead of failing an assertion.")]
    resolved();
    let file = operations.open_lock(&lock_path)?;
    operations.acquire_lock(&file)?;

    Ok(DestinationLock {
        path: path.to_owned(),
        _file: file,
    })
}

/// The lock for `identity` beneath `cache`, or in a namespace beneath `temporary()` when `cache`
/// is absent or unusable; `temporary` is consulted only then.
fn lock_path_from(identity: &Path, cache: Option<PathBuf>, temporary: impl FnOnce() -> PathBuf) -> io::Result<PathBuf> {
    let configured = cache.map(|cache| cache.join("spellotron").join("locks"));
    let directory = match configured {
        Some(directory) if secure_lock_directory(&directory).is_ok() => directory,
        Some(_) | None => {
            let directory = fallback_lock_directory(identity, &temporary());
            secure_lock_directory(&directory)?;
            directory
        }
    };

    let text = identity.to_string_lossy().into_owned();
    #[cfg(windows)]
    let text = text.replace('\\', "/").to_lowercase();
    let digest = hex(&Sha256::digest(text.as_bytes()).into());

    Ok(directory.join(format!("{digest}.lock")))
}

fn fallback_lock_directory(identity: &Path, temporary: &Path) -> PathBuf {
    let repository = identity.parent().unwrap_or(identity).to_string_lossy();
    let mut namespace = Sha256::new();
    #[cfg(unix)]
    {
        namespace.update(effective_uid().to_le_bytes());
    }
    #[cfg(not(unix))]
    {
        // #[gamma::skip(stmt.delete_call, literal.str_to_empty, literal.str_to_xyzzy, tag = "native-boundary", reason = "The user name separates fallback lock namespaces of different Windows accounts; observing that needs a second account or a mutated process environment.")]
        namespace.update(std::env::var_os("USERNAME").unwrap_or_default().to_string_lossy().as_bytes());
    }
    namespace.update(repository.as_bytes());

    temporary.join(format!("spellotron-locks-{}", hex(&namespace.finalize().into())))
}

fn secure_lock_directory(directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let metadata = fs::symlink_metadata(directory)?;
        let expected_uid = effective_uid();
        if !private_lock_directory_is_owned_by(metadata.is_dir(), metadata.file_type().is_symlink(), metadata.uid(), expected_uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "persistence lock directory is not private to the effective user",
            ));
        }
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(unix)]
const fn private_lock_directory_is_owned_by(is_directory: bool, is_symlink: bool, owner_uid: u32, effective_uid: u32) -> bool {
    is_directory && !is_symlink && owner_uid == effective_uid
}

fn destination_identity(path: &Utf8Path) -> io::Result<PathBuf> {
    let Some(name) = path.file_name() else {
        return fs::canonicalize(path).and_then(normalize_destination_identity);
    };

    match fs::canonicalize(path) {
        Ok(identity) => return normalize_destination_identity(identity),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let parent = match path.parent() {
        Some(parent) if !parent.as_str().is_empty() => parent,
        _ => Utf8Path::new("."),
    };
    let parent = fs::canonicalize(parent)?;

    #[cfg(unix)]
    {
        let case_insensitive = filesystem_is_case_insensitive(&parent)?;
        Ok(identity_in_parent(&parent, name.as_ref(), case_insensitive))
    }

    #[cfg(not(unix))]
    {
        Ok(parent.join(name))
    }
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::unnecessary_wraps,
        reason = "Unix identity normalization can fail while probing the filesystem"
    )
)]
fn normalize_destination_identity(identity: PathBuf) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let Some(name) = identity.file_name() else {
            return Ok(identity);
        };
        let parent = identity.parent().expect("canonical paths with a final component have a parent");
        let case_insensitive = filesystem_is_case_insensitive(parent)?;
        Ok(identity_in_parent(parent, name, case_insensitive))
    }

    #[cfg(not(unix))]
    {
        Ok(identity)
    }
}

#[cfg(unix)]
fn identity_in_parent(parent: &Path, name: &std::ffi::OsStr, case_insensitive: bool) -> PathBuf {
    if case_insensitive {
        parent.join(name.to_string_lossy().to_lowercase())
    } else {
        parent.join(name)
    }
}

#[cfg(unix)]
fn filesystem_is_case_insensitive(directory: &Path) -> io::Result<bool> {
    let probe = tempfile::Builder::new().prefix(".spellotron-case-probe-a").tempfile_in(directory)?;
    let alias = probe.path().with_file_name(
        probe
            .path()
            .file_name()
            .expect("tempfile names always have a final component")
            .to_string_lossy()
            .to_uppercase(),
    );

    match fs::metadata(alias) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn temporary(path: &Utf8Path) -> io::Result<(Utf8PathBuf, File)> {
    let mut numbers = temporary_numbers(&NEXT_TEMP);
    temporary_with(path, &mut numbers)
}

/// The bounded sequence of sibling-name numbers one reservation attempt draws from `counter`.
fn temporary_numbers(counter: &AtomicU64) -> impl Iterator<Item = u64> + '_ {
    (0..100).map(|_| counter.fetch_add(1, Ordering::Relaxed))
}

#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
fn temporary_candidate(path: &Utf8Path, number: u64) -> Utf8PathBuf {
    let parent = path.parent().unwrap_or(Utf8Path::new("."));
    let name = path.file_name().unwrap_or("file");
    parent.join(format!(".{name}.spellotron-{}-{number}", process::id()))
}

fn temporary_with(path: &Utf8Path, numbers: &mut dyn Iterator<Item = u64>) -> io::Result<(Utf8PathBuf, File)> {
    for number in numbers {
        let candidate = temporary_candidate(path, number);
        let opened = OpenOptions::new().write(true).create_new(true).open(&candidate);

        match opened {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not reserve a sibling temporary file",
    ))
}

fn durable(file: &mut File, operations: &dyn PersistenceOperations) -> io::Result<()> {
    operations.flush_staged(file)?;
    operations.sync_staged(file)
}

fn preserve_permissions(path: &Utf8Path, file: &File) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(metadata) => file.set_permissions(metadata.permissions()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(any(unix, windows))]
fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    atomicwrites::replace_atomic(source, destination)
}

#[cfg(not(any(unix, windows)))]
fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(any(unix, windows))]
fn atomic_create(source: &Path, destination: &Path) -> io::Result<()> {
    atomicwrites::move_atomic(source, destination)
}

trait PersistenceOperations {
    fn open_lock(&self, path: &Path) -> io::Result<File>;
    fn acquire_lock(&self, file: &File) -> io::Result<()>;
    fn flush_staged(&self, file: &mut File) -> io::Result<()>;
    fn sync_staged(&self, file: &File) -> io::Result<()>;
    fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()>;
    fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()>;
}

#[derive(Debug)]
struct RealOperations;

impl PersistenceOperations for RealOperations {
    fn open_lock(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "The handle is used only for an advisory whole-file lock, which LockFileEx grants with either read or write access and flock grants in any mode; write access is always requested.")]
                true,
            )
            .write(true)
            .create(true)
            .truncate(
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Lock files are created empty and never written, so truncating an existing one on open leaves it unchanged.")]
                false,
            )
            .open(path)
    }

    // #[gamma::skip(fn_value.ok, tag = "timeout", reason = "Without the lock, contention tests fail their exclusion assertion while a scoped worker still waits on a release channel owned outside the scope, so the scope never joins.")]
    fn acquire_lock(&self, file: &File) -> io::Result<()> {
        file.lock()
    }

    // #[gamma::skip(fn_value.ok, tag = "equivalent", reason = "std::fs::File writes go straight to the OS and its flush is a no-op that always returns Ok.")]
    fn flush_staged(&self, file: &mut File) -> io::Result<()> {
        file.flush()
    }

    // #[gamma::skip(fn_value.ok, tag = "native-boundary", reason = "Syncing the staged file only affects durability across a crash or power loss, which an in-process test cannot observe.")]
    fn sync_staged(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
        atomic_replace(source, destination)
    }

    fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()> {
        atomic_create(source, destination)
    }
}

#[cfg(not(any(unix, windows)))]
fn atomic_create(source: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(source, destination)?;
    fs::remove_file(source)
}

struct Cleanup(Utf8PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ignored = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::io::{self, Write as _};
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::{fs, process, thread};

    use camino::{Utf8Path, Utf8PathBuf};
    use tempfile::TempDir;

    #[cfg(unix)]
    use super::identity_in_parent;
    use super::{
        Persistence, PersistenceOperations, REAL_OPERATIONS, atomic_create, atomic_replace, create_using, create_using_locked,
        destination_identity, fallback_lock_directory, lock_path_from, preserve_permissions, replace_if_unchanged_using,
        replace_matching_locked, replace_using, replace_with, temporary_candidate, temporary_numbers, temporary_with,
    };
    #[cfg(unix)]
    use super::{effective_uid, private_lock_directory_is_owned_by, secure_lock_directory};
    use crate::word_list::{append_locked, append_with_policy};

    fn path(guard: &TempDir) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(guard.path().join("destination")).expect("a UTF-8 path")
    }

    fn test_volume_is_case_insensitive(guard: &TempDir) -> bool {
        let mixed_case = guard.path().join("SpellotronCaseProbe");
        let lowercase = guard.path().join("spellotroncaseprobe");
        fs::write(&mixed_case, b"probe").expect("case-sensitivity probe");
        let insensitive = lowercase.exists();
        fs::remove_file(mixed_case).expect("case-sensitivity probe cleanup");
        insensitive
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Failure {
        OpenLock,
        AcquireLock,
        FlushStaged,
        SyncStaged,
        AtomicCreate,
        AtomicReplace,
    }

    #[derive(Debug)]
    struct FailingOperations(Failure);

    impl FailingOperations {
        fn error(&self, operation: Failure) -> io::Result<()> {
            if self.0 == operation {
                Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    format!("injected {operation:?} failure"),
                ))
            } else {
                Ok(())
            }
        }
    }

    impl PersistenceOperations for FailingOperations {
        fn open_lock(&self, path: &Path) -> io::Result<fs::File> {
            self.error(Failure::OpenLock)?;
            REAL_OPERATIONS.open_lock(path)
        }

        fn acquire_lock(&self, file: &fs::File) -> io::Result<()> {
            self.error(Failure::AcquireLock)?;
            REAL_OPERATIONS.acquire_lock(file)
        }

        fn flush_staged(&self, file: &mut fs::File) -> io::Result<()> {
            self.error(Failure::FlushStaged)?;
            REAL_OPERATIONS.flush_staged(file)
        }

        fn sync_staged(&self, file: &fs::File) -> io::Result<()> {
            self.error(Failure::SyncStaged)?;
            REAL_OPERATIONS.sync_staged(file)
        }

        fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
            self.error(Failure::AtomicReplace)?;
            atomic_replace(source, destination)
        }

        fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()> {
            self.error(Failure::AtomicCreate)?;
            atomic_create(source, destination)
        }
    }

    fn assert_injected(error: &io::Error, operation: Failure) {
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(error.to_string(), format!("injected {operation:?} failure"));
    }

    fn assert_no_staged_file(guard: &TempDir) {
        let staged = fs::read_dir(guard.path())
            .expect("directory")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(".destination.spellotron-"))
            .collect::<Vec<_>>();
        assert!(staged.is_empty(), "staged siblings remain: {staged:?}");
    }

    struct ReplayOperations {
        errors: RefCell<std::collections::VecDeque<i32>>,
        renames: Cell<usize>,
        max_renames: usize,
        stage_failure: Option<Failure>,
    }

    impl ReplayOperations {
        fn new(errors: &[i32]) -> Self {
            Self {
                errors: RefCell::new(errors.iter().copied().collect()),
                renames: Cell::new(0),
                max_renames: errors.len() + 1,
                stage_failure: None,
            }
        }

        fn fail_stage(&self, phase: Failure) -> io::Result<()> {
            if self.stage_failure == Some(phase) {
                Err(io::Error::from_raw_os_error(5))
            } else {
                Ok(())
            }
        }
    }

    impl PersistenceOperations for ReplayOperations {
        fn open_lock(&self, path: &Path) -> io::Result<fs::File> {
            REAL_OPERATIONS.open_lock(path)
        }

        fn acquire_lock(&self, file: &fs::File) -> io::Result<()> {
            REAL_OPERATIONS.acquire_lock(file)
        }

        fn flush_staged(&self, file: &mut fs::File) -> io::Result<()> {
            self.fail_stage(Failure::FlushStaged)?;
            REAL_OPERATIONS.flush_staged(file)
        }

        fn sync_staged(&self, file: &fs::File) -> io::Result<()> {
            self.fail_stage(Failure::SyncStaged)?;
            REAL_OPERATIONS.sync_staged(file)
        }

        fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
            self.renames.set(self.renames.get() + 1);
            assert!(
                self.renames.get() <= self.max_renames,
                "a test permits only its scripted failures and one success"
            );
            if let Some(code) = self.errors.borrow_mut().pop_front() {
                Err(io::Error::from_raw_os_error(code))
            } else {
                atomic_replace(source, destination)
            }
        }

        fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()> {
            REAL_OPERATIONS.atomic_create(source, destination)
        }
    }

    #[test]
    fn word_list_production_policy_preserves_last_attempt_success_and_bounded_denial() {
        #[cfg(windows)]
        let cases = [(9, 10, true), (10, 11, true), (11, 11, false)];
        #[cfg(not(windows))]
        let cases = [(1, 1, false)];

        for (failures, expected_attempts, succeeds) in cases {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "alpha\n").expect("the test owns the list");
            let persistence = Persistence::owned();
            let lock = persistence.lock(&destination).expect("the insertion holds the destination lock");
            let operations = ReplayOperations::new(&vec![32; failures]);
            let mut delays = Vec::new();

            let result = append_with_policy(
                &lock,
                "beta",
                |delay| {
                    delays.push(delay);
                    assert_no_staged_file(&guard);
                    assert!(persistence.is_locked(&destination).expect("the same lock remains held"));
                },
                |lock, expected, next| replace_matching_locked(lock, expected, next, &mut || Ok(()), &operations),
            );

            let expected_contents = if succeeds {
                result.expect("the production budget permits the final insertion attempt");
                "alpha\nbeta\n"
            } else {
                assert_eq!(result.expect_err("the production budget is exhausted").raw_os_error(), Some(32));
                "alpha\n"
            };
            assert_eq!(
                fs::read_to_string(&destination).expect("the list remains readable"),
                expected_contents
            );
            assert_eq!(operations.renames.get(), expected_attempts);
            assert_eq!(delays, vec![std::time::Duration::from_millis(10); expected_attempts - 1]);
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn word_list_replay_preserves_an_editor_save_during_the_wait() {
        for (editor, expected, expected_renames) in [
            ("alpha\ngamma\n", "alpha\nbeta\ngamma\n", 2),
            (
                "# editor format\r\nalpha\r\n beta \r\ngamma\r\n",
                "# editor format\r\nalpha\r\n beta \r\ngamma\r\n",
                1,
            ),
        ] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "alpha\n").expect("the test owns the file");
            let persistence = Persistence::owned();
            let lock = persistence.lock(&destination).expect("the first writer holds the lock");
            let operations = ReplayOperations::new(&[32]);
            let mut delays = Vec::new();

            append_locked(
                &lock,
                "beta",
                1,
                |delay| {
                    delays.push(delay);
                    assert_no_staged_file(&guard);
                    assert!(persistence.is_locked(&destination).expect("the lock can be inspected"));
                    fs::write(&destination, editor).expect("the editor saves during the wait");
                },
                |lock, expected, next| {
                    assert!(persistence.is_locked(&destination)?);
                    replace_matching_locked(lock, expected, next, &mut || Ok(()), &operations)
                },
            )
            .expect("the original insertion replays against the editor's saved contents");

            assert_eq!(fs::read_to_string(&destination).expect("the list is readable"), expected);
            assert_eq!(operations.renames.get(), expected_renames);
            assert_eq!(delays, [std::time::Duration::from_millis(10)]);
            assert_no_staged_file(&guard);
            drop(lock);
            assert!(!persistence.is_locked(&destination).expect("the update released the lock"));
        }
    }

    #[test]
    fn word_list_replay_does_not_recreate_a_deleted_list() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "alpha\n").expect("the test owns the file");
        let lock = Persistence::owned().lock(&destination).expect("the destination can be locked");
        let operations = ReplayOperations::new(&[5]);
        let mut waits = 0;

        let error = append_locked(
            &lock,
            "beta",
            1,
            |_| {
                waits += 1;
                assert_no_staged_file(&guard);
                fs::remove_file(&destination).expect("the editor deletes the list");
            },
            |lock, expected, next| replace_matching_locked(lock, expected, next, &mut || Ok(()), &operations),
        )
        .expect_err("a list observed before the retry must not be recreated");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!destination.exists());
        assert_eq!((operations.renames.get(), waits), (1, 1));
        assert_no_staged_file(&guard);
    }

    #[test]
    fn word_list_staging_conflict_preserves_editor_bytes_without_a_rename() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "alpha\n").expect("the test owns the file");
        let lock = Persistence::owned().lock(&destination).expect("the destination can be locked");
        let operations = ReplayOperations::new(&[]);
        let error = append_locked(
            &lock,
            "beta",
            2,
            |_| panic!("a detected conflict must not retry"),
            |lock, expected, next| {
                replace_matching_locked(lock, expected, next, &mut || fs::write(&destination, "alpha\ngamma\n"), &operations)
            },
        )
        .expect_err("the editor changed the list while the new stage was prepared");

        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "word list changed while adding a word");
        assert_eq!(fs::read_to_string(&destination).expect("the editor file remains"), "alpha\ngamma\n");
        assert_eq!(operations.renames.get(), 0);
        assert_no_staged_file(&guard);
    }

    #[test]
    fn initial_word_list_creation_is_exclusive_under_its_lock() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        let persistence = Persistence::owned();
        crate::word_list::append(&persistence, &destination, "beta").expect("an initially missing list is created");
        assert_eq!(fs::read_to_string(&destination).expect("the created list is readable"), "beta\n");
        fs::remove_file(&destination).expect("reset the owned destination");
        let lock = persistence.lock(&destination).expect("the absent destination can be locked");
        let error = create_using_locked(
            &lock,
            &mut |file| file.write_all(b"beta\n"),
            &mut || fs::write(&destination, "alpha\ngamma\n"),
            &REAL_OPERATIONS,
        )
        .expect_err("a competing creator must not be overwritten");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&destination).expect("the competing list remains"),
            "alpha\ngamma\n"
        );
        assert_no_staged_file(&guard);
    }

    #[test]
    fn word_list_native_retry_budget_preserves_the_final_error_and_last_attempt_success() {
        for code in [5, 32] {
            for (budget, failures) in [(0, 0), (0, 1), (2, 0), (2, 1), (2, 2), (2, 3)] {
                let guard = TempDir::new().expect("a temporary directory");
                let destination = path(&guard);
                fs::write(&destination, "alpha\n").expect("the test owns the file");
                let lock = Persistence::owned().lock(&destination).expect("the destination can be locked");
                let operations = ReplayOperations::new(&vec![code; failures]);
                let mut delays = Vec::new();
                let result = append_locked(
                    &lock,
                    "beta",
                    budget,
                    |delay| {
                        assert_no_staged_file(&guard);
                        delays.push(delay);
                    },
                    |lock, expected, next| replace_matching_locked(lock, expected, next, &mut || Ok(()), &operations),
                );
                let expected_contents = if failures <= usize::from(budget) {
                    result.expect("the insertion succeeds through the final allowed attempt");
                    "alpha\nbeta\n"
                } else {
                    assert_eq!(
                        result.expect_err("persistent native denial remains an error").raw_os_error(),
                        Some(code)
                    );
                    "alpha\n"
                };
                assert_eq!(fs::read_to_string(&destination).expect("the list is readable"), expected_contents);
                assert_eq!(operations.renames.get(), failures.min(usize::from(budget)) + 1);
                assert_eq!(
                    delays,
                    vec![std::time::Duration::from_millis(10); failures.min(usize::from(budget))]
                );
                assert_no_staged_file(&guard);
            }
        }
    }

    #[test]
    fn word_list_unrelated_and_later_native_errors_are_immediate() {
        for codes in [&[2][..], &[112][..], &[32, 112][..], &[5, 32, 112][..], &[5, 32, 5][..]] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "alpha\n").expect("the test owns the file");
            let lock = Persistence::owned().lock(&destination).expect("the destination can be locked");
            let operations = ReplayOperations::new(codes);
            let mut waits = 0;
            let error = append_locked(
                &lock,
                "beta",
                2,
                |_| waits += 1,
                |lock, expected, next| replace_matching_locked(lock, expected, next, &mut || Ok(()), &operations),
            )
            .expect_err("unrelated native failures must propagate");

            assert_eq!(error.raw_os_error(), codes.last().copied());
            assert_eq!(operations.renames.get(), codes.len());
            assert_eq!(waits, codes.len() - 1);
            assert_eq!(fs::read_to_string(&destination).expect("the old list remains"), "alpha\n");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn word_list_staging_denial_is_not_a_retryable_rename_failure() {
        for phase in [Failure::FlushStaged, Failure::SyncStaged] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "alpha\n").expect("the test owns the file");
            let lock = Persistence::owned().lock(&destination).expect("the destination can be locked");
            let operations = ReplayOperations {
                stage_failure: Some(phase),
                ..ReplayOperations::new(&[])
            };
            let mut commits = 0;
            let error = append_locked(
                &lock,
                "beta",
                2,
                |_| panic!("staging denial must not retry"),
                |lock, expected, next| {
                    commits += 1;
                    replace_matching_locked(lock, expected, next, &mut || Ok(()), &operations)
                },
            )
            .expect_err("code 5 before the native commit is not replayable");

            assert_eq!(error.raw_os_error(), Some(5));
            assert_eq!((commits, operations.renames.get()), (1, 0));
            assert_eq!(fs::read_to_string(&destination).expect("the old list remains"), "alpha\n");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn conditional_native_failure_keeps_its_one_shot_error_mapping() {
        for code in [5, 32, 112] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "old").expect("the test owns the file");
            let operations = ReplayOperations::new(&[code]);
            let error = replace_if_unchanged_using(&Persistence::owned(), &destination, b"old", b"new", || Ok(()), &operations)
                .expect_err("conditional callers still receive the actual native error");

            assert_eq!(error.raw_os_error(), Some(code));
            assert_eq!(operations.renames.get(), 1);
            assert_eq!(fs::read_to_string(&destination).expect("the old file remains"), "old");
            assert_no_staged_file(&guard);
        }
    }

    #[cfg(windows)]
    #[test]
    fn original_word_list_appends_recover_after_an_observed_destination_reader_failure() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::time::Duration;

        for share_mode in [0x1 | 0x2 | 0x4, 0x1 | 0x2] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "alpha\n").expect("the temporary directory is writable");
            let persistence = Persistence::owned();
            let first_released = AtomicBool::new(false);
            let reader = fs::OpenOptions::new()
                .read(true)
                .share_mode(share_mode)
                .open(&destination)
                .expect("an ordinary reader or one without delete sharing");
            thread::scope(|scope| {
                let reader = reader;
                let (failed_tx, failed_rx) = mpsc::channel();
                let (resume_tx, resume_rx) = mpsc::channel();
                let (resolved_tx, resolved_rx) = mpsc::channel();
                let (persistence, destination, first_released) = (&persistence, &destination, &first_released);
                let first = scope.spawn(move || {
                    let lock = persistence.lock(destination)?;
                    let mut resume = Some(resume_rx);
                    let result = append_locked(
                        &lock,
                        "beta",
                        2,
                        |delay| {
                            if let Some(resume) = resume.take() {
                                failed_tx.send(delay).expect("the coordinator waits for a real failed commit");
                                resume.recv().expect("the reader is released before replaying");
                            } else {
                                thread::sleep(delay);
                            }
                        },
                        |lock, expected, next| {
                            assert!(persistence.is_locked(destination)?);
                            lock.replace_matching(expected, next)
                        },
                    );
                    first_released.store(true, Ordering::SeqCst);
                    result
                });
                assert_eq!(
                    failed_rx.recv().expect("the real commit failed while the reader is held"),
                    Duration::from_millis(10)
                );
                let second = scope.spawn(move || {
                    let operations = ObservedLock {
                        blocked: resolved_tx,
                        released: first_released,
                    };
                    let lock = super::lock_using(persistence, destination, &operations)?;
                    append_with_policy(&lock, "gamma", thread::sleep, super::DestinationLock::replace_matching)
                });
                resolved_rx
                    .recv()
                    .expect("the second append resolved its lock path and found the lock held");
                drop(reader);
                resume_tx.send(()).expect("the first append is paused before its retry");

                first
                    .join()
                    .expect("the first writer did not panic")
                    .expect("the original beta append survives the reader");
                second
                    .join()
                    .expect("the second writer did not panic")
                    .expect("the original gamma append survives the reader");
            });

            assert_eq!(
                fs::read_to_string(&destination).expect("the list is readable"),
                "alpha\nbeta\ngamma\n"
            );
            crate::word_list::append(&persistence, &destination, "beta").expect("an existing word is accepted");
            assert_eq!(
                fs::read_to_string(&destination).expect("the list is readable"),
                "alpha\nbeta\ngamma\n"
            );
            assert_no_staged_file(&guard);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_permanent_destination_reader_returns_the_native_error_and_cleans_the_stage() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "alpha\n").expect("the temporary directory is writable");
        let persistence = Persistence::owned();
        let reader = fs::File::open(&destination).expect("the destination exists");

        let lock = persistence.lock(&destination).expect("the destination can be locked");
        let mut delays = Vec::new();
        let error = append_locked(
            &lock,
            "beta",
            2,
            |delay| delays.push(delay),
            super::DestinationLock::replace_matching,
        )
        .expect_err("a reader held through the retry budget remains an error");

        assert!(matches!(error.raw_os_error(), Some(5 | 32)), "{error:?}");
        assert_eq!(fs::read_to_string(&destination).expect("the destination is readable"), "alpha\n");
        assert_eq!(delays, vec![std::time::Duration::from_millis(10); 2]);
        assert_no_staged_file(&guard);
        drop(lock);
        assert!(!persistence.is_locked(&destination).expect("the lock can be inspected"));
        drop(reader);
        crate::word_list::append(&persistence, &destination, "beta").expect("the released reader no longer prevents the insertion");
        assert_eq!(
            fs::read_to_string(&destination).expect("the destination is readable"),
            "alpha\nbeta\n"
        );
    }

    #[test]
    fn non_failing_atomic_operation_wrappers_delegate_to_the_platform() {
        let guard = TempDir::new().expect("a temporary directory");
        let replaced = guard.path().join("replaced");
        let replacement = guard.path().join("replacement");
        fs::write(&replaced, "old").expect("old destination");
        fs::write(&replacement, "new").expect("replacement");

        FailingOperations(Failure::OpenLock)
            .atomic_replace(&replacement, &replaced)
            .expect("replacement delegates");
        assert_eq!(fs::read_to_string(&replaced).expect("readable"), "new");

        let created = guard.path().join("created");
        let creation = guard.path().join("creation");
        fs::write(&creation, "created").expect("creation source");
        FailingOperations(Failure::OpenLock)
            .atomic_create(&creation, &created)
            .expect("creation delegates");
        assert_eq!(fs::read_to_string(created).expect("readable"), "created");
    }

    #[test]
    fn a_failed_replacement_preserves_the_old_file() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        let before_commit = || Ok(());
        before_commit().expect("the injected commit hook succeeds");

        let error = replace_using(
            &Persistence::owned(),
            &destination,
            |file| {
                file.write_all(b"partial")?;
                Err(io::Error::new(io::ErrorKind::WriteZero, "injected failure"))
            },
            before_commit,
            &REAL_OPERATIONS,
        )
        .expect_err("the write fails");

        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
        assert_no_staged_file(&guard);
    }

    #[test]
    fn exclusive_creation_preserves_a_competing_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let error = create_using(
            &Persistence::owned(),
            &destination,
            |file| file.write_all(b"ours"),
            || {
                fs::write(&destination, "theirs")?;
                Ok(())
            },
            &REAL_OPERATIONS,
        )
        .expect_err("the competing file wins");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "theirs");
    }

    #[test]
    fn a_pre_commit_failure_preserves_the_old_file() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let error = replace_using(
            &Persistence::owned(),
            &destination,
            |file| file.write_all(b"new"),
            || Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected pre-commit failure")),
            &REAL_OPERATIONS,
        )
        .expect_err("the commit is refused");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
    }

    #[test]
    fn exhausting_sibling_names_is_an_explicit_error() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        let occupied = guard.path().join(format!(".destination.spellotron-{}-0", process::id()));
        fs::write(occupied, "occupied").expect("written");

        let mut numbers = (0..100).map(|_| 0);
        let error = temporary_with(&destination, &mut numbers).expect_err("every candidate collides");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("reserve a sibling"));
    }

    #[test]
    fn an_unusable_temporary_directory_reports_its_open_error() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard).parent().expect("parent").join("missing/destination");
        let mut numbers = core::iter::once(0);

        let error = temporary_with(&destination, &mut numbers).expect_err("the parent is absent");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn permission_metadata_errors_are_not_treated_as_an_absent_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        let file = fs::File::open(&destination).expect("open");

        let error = preserve_permissions(camino::Utf8Path::new("\0"), &file).expect_err("the path is invalid");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_bare_relative_destination_is_keyed_in_the_current_directory() {
        let identity = destination_identity(camino::Utf8Path::new("destination")).expect("identity");

        assert_eq!(
            identity,
            fs::canonicalize(".").expect("the current directory exists").join("destination")
        );
    }

    #[test]
    fn destination_identity_propagates_invalid_path_errors() {
        let error = destination_identity(camino::Utf8Path::new("\0")).expect_err("the path is invalid");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn an_absent_destination_is_keyed_in_its_own_parent() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = Utf8PathBuf::from_path_buf(guard.path().join("absent")).expect("a UTF-8 path");

        assert_eq!(
            destination_identity(&destination).expect("identity"),
            fs::canonicalize(guard.path())
                .expect("the temporary directory exists")
                .join("absent")
        );
    }

    #[test]
    fn one_reservation_draws_one_hundred_consecutive_numbers() {
        let counter = core::sync::atomic::AtomicU64::new(7);

        assert!(temporary_numbers(&counter).eq(7..107));
    }

    #[test]
    fn a_path_without_parent_or_name_stages_a_default_name_here() {
        let candidate = temporary_candidate(camino::Utf8Path::new(""), 7);

        assert_eq!(
            candidate,
            camino::Utf8Path::new(".").join(format!(".file.spellotron-{}-7", process::id()))
        );
    }

    #[test]
    #[cfg_attr(
        not(any(windows, target_os = "macos")),
        ignore = "temporary directories are case-sensitive on this platform"
    )]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn existing_case_aliases_share_a_lock_identity() {
        let guard = TempDir::new().expect("a temporary directory");
        assert!(
            test_volume_is_case_insensitive(&guard),
            "this test needs a case-insensitive temporary directory; run it with TMPDIR on one"
        );

        let mixed_case = guard.path().join("Destination");
        let lowercase = guard.path().join("destination");
        fs::write(&mixed_case, b"contents").expect("destination");

        assert_eq!(
            destination_identity(camino::Utf8Path::from_path(&mixed_case).expect("a UTF-8 mixed-case destination"))
                .expect("mixed-case identity"),
            destination_identity(camino::Utf8Path::from_path(&lowercase).expect("a UTF-8 lowercase destination"))
                .expect("lowercase identity")
        );
    }

    #[cfg(unix)]
    #[test]
    fn destination_identity_folds_only_on_case_insensitive_unix_filesystems() {
        let parent = Path::new("/parent");
        let name = OsStr::new("Destination");

        assert_eq!(identity_in_parent(parent, name, false), Path::new("/parent/Destination"));
        assert_eq!(identity_in_parent(parent, name, true), Path::new("/parent/destination"));
    }

    #[test]
    #[cfg_attr(
        not(any(windows, target_os = "macos")),
        ignore = "temporary directories are case-sensitive on this platform"
    )]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn nonexistent_case_aliases_share_a_lock_hash_on_case_insensitive_filesystems() {
        let guard = TempDir::new().expect("a temporary directory");
        assert!(
            test_volume_is_case_insensitive(&guard),
            "this test needs a case-insensitive temporary directory; run it with TMPDIR on one"
        );

        let mixed_case = Utf8PathBuf::from_path_buf(guard.path().join("MissingDestination")).expect("a UTF-8 path");
        let lowercase = Utf8PathBuf::from_path_buf(guard.path().join("missingdestination")).expect("a UTF-8 path");
        let cache = guard.path().join("cache");
        let temporary = guard.path().join("temporary");
        fs::create_dir(&temporary).expect("fallback temporary directory");
        let mixed_identity = destination_identity(&mixed_case).expect("mixed-case identity");
        let lowercase_identity = destination_identity(&lowercase).expect("lowercase identity");

        assert_eq!(
            lock_path_from(&mixed_identity, Some(cache.clone()), || temporary.clone()).expect("mixed-case lock"),
            lock_path_from(&lowercase_identity, Some(cache), || temporary.clone()).expect("lowercase lock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_filesystem_root_is_its_own_destination_identity() {
        assert_eq!(
            destination_identity(camino::Utf8Path::new("/")).expect("identity"),
            PathBuf::from("/")
        );
    }

    #[test]
    fn compare_before_replace_reports_a_missing_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let error = Persistence::owned()
            .replace_if_unchanged(&destination, b"old", b"new")
            .expect_err("the destination is absent");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_change_at_the_last_precommit_hook_is_not_overwritten() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let unchanged = replace_if_unchanged_using(
            &Persistence::owned(),
            &destination,
            b"old",
            b"ours",
            || fs::write(&destination, "theirs"),
            &REAL_OPERATIONS,
        )
        .expect("the final comparison succeeds");

        assert!(!unchanged);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "theirs");
    }

    /// The real operations, except that acquiring the destination lock reports finding it held,
    /// then fails unless its holder had released it by the time the lock was granted.
    struct ObservedLock<'a> {
        blocked: mpsc::Sender<()>,
        released: &'a AtomicBool,
    }

    impl PersistenceOperations for ObservedLock<'_> {
        fn open_lock(&self, path: &Path) -> io::Result<fs::File> {
            REAL_OPERATIONS.open_lock(path)
        }

        fn acquire_lock(&self, file: &fs::File) -> io::Result<()> {
            match file.try_lock() {
                Err(fs::TryLockError::WouldBlock) => {
                    self.blocked
                        .send(())
                        .expect("the coordinator waits for the writer to reach the lock");
                }
                Ok(()) => return Err(io::Error::other("the destination lock was not held")),
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
            REAL_OPERATIONS.acquire_lock(file)?;
            if self.released.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(io::Error::other("the destination lock was granted while it was still held"))
            }
        }

        fn flush_staged(&self, file: &mut fs::File) -> io::Result<()> {
            REAL_OPERATIONS.flush_staged(file)
        }

        fn sync_staged(&self, file: &fs::File) -> io::Result<()> {
            REAL_OPERATIONS.sync_staged(file)
        }

        fn atomic_replace(&self, source: &Path, destination: &Path) -> io::Result<()> {
            atomic_replace(source, destination)
        }

        fn atomic_create(&self, source: &Path, destination: &Path) -> io::Result<()> {
            atomic_create(source, destination)
        }
    }

    type Entrypoint = fn(&Persistence, &Utf8Path, &dyn PersistenceOperations) -> io::Result<()>;

    #[test]
    fn every_persistence_entrypoint_waits_for_the_destination_lock() {
        let entrypoints: [(&str, Option<&str>, Entrypoint); 3] = [
            ("replace", Some("old"), |persistence, path, operations| {
                replace_with(persistence, path, b"new", operations)
            }),
            ("create", None, |persistence, path, operations| {
                create_using(persistence, path, |file| file.write_all(b"new"), || Ok(()), operations)
            }),
            ("replace_if_unchanged", Some("old"), |persistence, path, operations| {
                replace_if_unchanged_using(persistence, path, b"old", b"new", || Ok(()), operations)?
                    .then_some(())
                    .ok_or_else(|| io::Error::other("the unchanged destination was not replaced"))
            }),
        ];

        for (name, existing, entrypoint) in entrypoints {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            if let Some(existing) = existing {
                fs::write(&destination, existing).expect("written");
            }
            let persistence = Persistence::owned();
            let held = persistence.lock(&destination).expect("the first writer holds the lock");
            let released = AtomicBool::new(false);
            let (blocked, reached) = mpsc::channel();

            thread::scope(|scope| {
                let operations = ObservedLock {
                    blocked,
                    released: &released,
                };
                let (persistence, destination) = (&persistence, &destination);
                let worker = scope.spawn(move || entrypoint(persistence, destination, &operations));

                reached.recv().expect("the second writer reaches the held lock");
                assert_eq!(
                    fs::read_to_string(destination).ok().as_deref(),
                    existing,
                    "{name} wrote while the lock was held"
                );
                released.store(true, Ordering::SeqCst);
                drop(held);
                worker
                    .join()
                    .expect("the writer did not panic")
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
            });

            assert_eq!(fs::read_to_string(&destination).expect("readable"), "new", "{name}");
        }
    }

    #[test]
    fn independent_destination_lock_handles_contend() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        let persistence = Persistence::owned();
        let held = persistence.lock(&destination).expect("the first writer holds the lock");
        let path = persistence
            .lock_path(&destination)
            .expect("the same destination resolves to its lock");
        let contender = REAL_OPERATIONS.open_lock(&path).expect("a second independent handle");
        assert!(matches!(contender.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(held);
        REAL_OPERATIONS.acquire_lock(&contender).expect("the released lock is available");
    }

    #[test]
    fn locks_are_kept_in_the_chosen_directory() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        let locks = TempDir::new().expect("a lock directory");
        let persistence = Persistence::new(Some(locks.path().to_path_buf()));

        let path = persistence.lock_path(&destination).expect("a lock path");

        assert_eq!(path.parent(), Some(locks.path().join("spellotron").join("locks").as_path()));
    }
    #[test]
    fn replacing_a_directory_reports_the_commit_failure() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::create_dir(&destination).expect("directory");

        let error = replace_using(
            &Persistence::owned(),
            &destination,
            |file| file.write_all(b"new"),
            || Ok(()),
            &REAL_OPERATIONS,
        )
        .expect_err("a file cannot replace a directory");

        assert!(
            [
                io::ErrorKind::IsADirectory,
                io::ErrorKind::PermissionDenied,
                io::ErrorKind::InvalidInput
            ]
            .contains(&error.kind()),
            "{error:?}"
        );
        assert!(
            destination.is_dir(),
            "the failed replacement must preserve the destination directory"
        );
    }

    #[test]
    fn public_persistence_helpers_cover_create_replace_and_compare() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let persistence = Persistence::owned();
        persistence.create(&destination, b"one").expect("created");
        assert!(persistence.replace_if_unchanged(&destination, b"one", b"two").expect("compared"));
        persistence.replace(&destination, b"three").expect("replaced");

        assert_eq!(fs::read(&destination).expect("readable"), b"three");
        assert_eq!(
            fs::read_dir(guard.path()).expect("directory").flatten().count(),
            1,
            "no lock or staging artifact is left beside the destination"
        );
        assert!(!persistence.lock_path(&destination).expect("lock path").starts_with(guard.path()));
    }

    #[test]
    fn a_missing_user_cache_uses_a_secure_external_fallback_lock() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let fallback = guard.path().join("system-temp");
        fs::create_dir(&fallback).expect("system temporary directory");
        let identity = destination_identity(&destination).expect("canonical destination");

        let lock = lock_path_from(&identity, None, || fallback.clone()).expect("fallback lock path");

        assert!(
            lock.parent()
                .and_then(Path::file_name)
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with("spellotron-locks-"))
        );
        assert_ne!(lock.parent(), destination.parent().map(camino::Utf8Path::as_std_path));
        assert_eq!(lock.extension().and_then(|value| value.to_str()), Some("lock"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            assert_eq!(
                fs::metadata(lock.parent().expect("lock directory"))
                    .expect("lock directory metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn an_inaccessible_configured_cache_uses_the_same_fallback_namespace_as_no_cache() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let cache = guard.path().join("configured-cache");
        fs::create_dir(&cache).expect("configured cache");
        fs::write(cache.join("spellotron"), "not a directory").expect("inaccessible cache namespace");
        let identity = destination_identity(&destination).expect("canonical destination");

        let configured = lock_path_from(&identity, Some(cache), || temporary.clone()).expect("fallback from configured cache");
        let absent = lock_path_from(&identity, None, || temporary.clone()).expect("fallback without configured cache");

        assert_eq!(configured, absent, "all processes must converge on the fallback lock");
        assert!(configured.starts_with(&temporary));
    }

    #[test]

    fn independent_fallback_lock_handles_contend() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        let identity = destination_identity(&destination).expect("canonical destination");
        let cache = guard.path().join("configured-cache");
        fs::create_dir(&cache).expect("configured cache");
        fs::write(cache.join("spellotron"), "not a directory").expect("inaccessible cache namespace");
        let temporary = guard.path().join("system-temp");
        let configured = lock_path_from(&identity, Some(cache), || temporary.clone()).expect("configured fallback");
        let absent = lock_path_from(&identity, None, || temporary.clone()).expect("fallback without a cache");
        assert_eq!(configured, absent);
        let held = REAL_OPERATIONS.open_lock(&configured).expect("first lock handle");
        REAL_OPERATIONS.acquire_lock(&held).expect("first writer holds the lock");
        let contender = REAL_OPERATIONS.open_lock(&absent).expect("independent fallback handle");
        assert!(matches!(contender.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        drop(held);
        REAL_OPERATIONS
            .acquire_lock(&contender)
            .expect("the released fallback lock is available");
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_configured_lock_path_falls_back_securely() {
        use std::os::unix::fs::PermissionsExt as _;

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("writable destination");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let cache = guard.path().join("configured-cache");
        let spellotron = cache.join("spellotron");
        fs::create_dir_all(&spellotron).expect("configured cache namespace");
        fs::set_permissions(&spellotron, fs::Permissions::from_mode(0o500)).expect("read-only cache namespace");
        let identity = destination_identity(&destination).expect("canonical destination");

        let selected = lock_path_from(&identity, Some(cache), || temporary.clone()).expect("a usable lock namespace");

        assert!(selected.starts_with(&temporary));
        fs::set_permissions(spellotron, fs::Permissions::from_mode(0o700)).expect("restore cleanup access");
    }

    #[cfg(unix)]
    #[test]
    fn private_lock_ownership_uses_the_effective_user_not_the_destination_owner() {
        let effective = effective_uid();
        let different_destination_owner = effective.wrapping_add(1);

        assert!(private_lock_directory_is_owned_by(true, false, effective, effective));
        assert!(!private_lock_directory_is_owned_by(
            true,
            false,
            different_destination_owner,
            effective
        ));
        assert!(!private_lock_directory_is_owned_by(false, false, effective, effective));
        assert!(!private_lock_directory_is_owned_by(true, true, effective, effective));
    }

    #[cfg(unix)]
    #[test]
    fn fallback_lock_directory_rejects_a_symlinked_namespace() {
        use std::os::unix::fs::symlink;

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("destination");
        let temporary = guard.path().join("system-temp");
        fs::create_dir(&temporary).expect("system temporary directory");
        let identity = destination_identity(&destination).expect("canonical destination");
        let directory = fallback_lock_directory(&identity, &temporary);
        fs::create_dir_all(directory.parent().expect("namespace parent")).expect("namespace parent");
        symlink(guard.path(), &directory).expect("hostile namespace symlink");

        let error = secure_lock_directory(&directory).expect_err("symlink is rejected");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn lock_open_and_acquisition_failures_are_propagated_exactly() {
        for operation in [Failure::OpenLock, Failure::AcquireLock] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "old").expect("written");

            let error =
                replace_with(&Persistence::owned(), &destination, b"new", &FailingOperations(operation)).expect_err("the lock fails");

            assert_injected(&error, operation);
            assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn staged_flush_and_sync_failures_preserve_and_clean_up() {
        for operation in [Failure::FlushStaged, Failure::SyncStaged] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "old").expect("written");

            let error =
                replace_with(&Persistence::owned(), &destination, b"new", &FailingOperations(operation)).expect_err("durability fails");

            assert_injected(&error, operation);
            assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn atomic_create_failure_leaves_no_destination_or_staged_file() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let error = create_using(
            &Persistence::owned(),
            &destination,
            |file| file.write_all(b"new"),
            || Ok(()),
            &FailingOperations(Failure::AtomicCreate),
        )
        .expect_err("atomic creation fails");

        assert_injected(&error, Failure::AtomicCreate);
        assert!(!destination.exists());
        assert_no_staged_file(&guard);
    }

    #[test]
    fn atomic_replace_failure_preserves_destination_and_cleans_up() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let error = replace_with(
            &Persistence::owned(),
            &destination,
            b"new",
            &FailingOperations(Failure::AtomicReplace),
        )
        .expect_err("atomic replacement fails");

        assert_injected(&error, Failure::AtomicReplace);
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
        assert_no_staged_file(&guard);
    }

    #[cfg(unix)]
    #[test]
    fn replacement_preserves_unix_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o640)).expect("permissions set");

        Persistence::owned().replace(&destination, b"new").expect("replaced");

        assert_eq!(fs::metadata(&destination).expect("metadata").permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn a_staged_sibling_name_too_long_for_the_filesystem_fails_every_entrypoint() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = Utf8PathBuf::from_path_buf(guard.path().join("d".repeat(240))).expect("a UTF-8 path");

        let replaced = Persistence::owned()
            .replace(&destination, b"new")
            .expect_err("the staged sibling name exceeds the component limit");
        let compared = Persistence::owned()
            .replace_if_unchanged(&destination, b"old", b"new")
            .expect_err("the staged sibling name exceeds the component limit");
        let created = Persistence::owned()
            .create(&destination, b"new")
            .expect_err("the staged sibling name exceeds the component limit");
        let appended = crate::word_list::append(&Persistence::owned(), &destination, "beta")
            .expect_err("the original append must propagate its exclusive-creation failure");

        assert_eq!(replaced.kind(), io::ErrorKind::InvalidFilename);
        assert_eq!(compared.kind(), io::ErrorKind::InvalidFilename);
        assert_eq!(created.kind(), io::ErrorKind::InvalidFilename);
        assert_eq!(appended.kind(), io::ErrorKind::InvalidFilename);
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(guard.path()).expect("the owned directory is readable").count(), 0);
    }

    #[test]
    fn compare_before_replace_propagates_lock_failures() {
        for operation in [Failure::OpenLock, Failure::AcquireLock] {
            let guard = TempDir::new().expect("a temporary directory");
            let destination = path(&guard);
            fs::write(&destination, "old").expect("written");

            let error = replace_if_unchanged_using(
                &Persistence::owned(),
                &destination,
                b"old",
                b"new",
                || Ok(()),
                &FailingOperations(operation),
            )
            .expect_err("the lock fails");

            assert_injected(&error, operation);
            assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
            assert_no_staged_file(&guard);
        }
    }

    #[test]
    fn compare_before_replace_propagates_flush_and_revalidation_failures() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        let flushed = replace_if_unchanged_using(
            &Persistence::owned(),
            &destination,
            b"old",
            b"new",
            || Ok(()),
            &FailingOperations(Failure::FlushStaged),
        )
        .expect_err("the staged flush fails");
        let revalidated = replace_if_unchanged_using(
            &Persistence::owned(),
            &destination,
            b"old",
            b"new",
            || Err(io::Error::other("injected revalidation failure")),
            &REAL_OPERATIONS,
        )
        .expect_err("the revalidation hook fails");

        assert_injected(&flushed, Failure::FlushStaged);
        assert_eq!(revalidated.to_string(), "injected revalidation failure");
        assert_eq!(fs::read_to_string(&destination).expect("readable"), "old");
        assert_no_staged_file(&guard);
    }

    #[test]
    fn exclusive_creation_propagates_write_flush_and_commit_hook_failures() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);

        let written = create_using(
            &Persistence::owned(),
            &destination,
            |_file| Err(io::Error::other("injected write failure")),
            || Ok(()),
            &REAL_OPERATIONS,
        )
        .expect_err("the write fails");
        let flushed = create_using(
            &Persistence::owned(),
            &destination,
            |file| file.write_all(b"new"),
            || Ok(()),
            &FailingOperations(Failure::FlushStaged),
        )
        .expect_err("the staged flush fails");
        let committed = create_using(
            &Persistence::owned(),
            &destination,
            |file| file.write_all(b"new"),
            || Err(io::Error::other("injected commit failure")),
            &REAL_OPERATIONS,
        )
        .expect_err("the commit hook fails");

        assert_eq!(written.to_string(), "injected write failure");
        assert_injected(&flushed, Failure::FlushStaged);
        assert_eq!(committed.to_string(), "injected commit failure");
        assert!(!destination.exists());
        assert_no_staged_file(&guard);
    }

    #[test]
    fn a_usable_configured_cache_holds_the_lock_namespace() {
        let guard = TempDir::new().expect("a temporary directory");
        let cache = guard.path().join("configured-cache");
        let temporary = guard.path().join("system-temp");

        let lock =
            lock_path_from(&guard.path().join("destination"), Some(cache.clone()), || temporary.clone()).expect("configured lock path");

        assert_eq!(lock.parent(), Some(cache.join("spellotron").join("locks").as_path()));
        assert!(!temporary.exists());
    }

    #[test]
    fn an_unusable_fallback_namespace_is_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let temporary = guard.path().join("not-a-directory");
        fs::write(&temporary, "file").expect("a file where the temporary directory should be");

        let error = lock_path_from(&guard.path().join("destination"), None, || temporary.clone())
            .expect_err("the fallback namespace cannot be created");

        #[cfg(windows)]
        let expected = io::ErrorKind::AlreadyExists;
        #[cfg(not(windows))]
        let expected = io::ErrorKind::NotADirectory;
        assert_eq!(error.kind(), expected);
    }

    #[test]
    fn fallback_namespaces_are_separated_by_destination_directory() {
        let temporary = Path::new("system-temp");

        assert_ne!(
            fallback_lock_directory(&Path::new("first").join("destination"), temporary),
            fallback_lock_directory(&Path::new("second").join("destination"), temporary)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_lock_names_fold_separators_and_case() {
        let guard = TempDir::new().expect("a temporary directory");
        let cache = guard.path().join("configured-cache");
        let temporary = guard.path().join("system-temp");
        let lock =
            |identity: &str| lock_path_from(Path::new(identity), Some(cache.clone()), || temporary.clone()).expect("configured lock path");

        assert_eq!(lock(r"C:\Dir\Name"), lock("c:/dir/name"));
        assert_ne!(lock("C:/dir/ß"), lock("C:/dir/SS"));
    }

    #[cfg(windows)]
    #[test]
    fn replacement_overwrites_an_existing_windows_destination() {
        let guard = TempDir::new().expect("a temporary directory");
        let destination = path(&guard);
        fs::write(&destination, "old").expect("written");

        Persistence::owned()
            .replace(&destination, b"new")
            .expect("Windows replacement succeeds");

        assert_eq!(fs::read(&destination).expect("readable"), b"new");
    }
}
