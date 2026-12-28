// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, process};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{ANALYSIS_VERSIONS, Language, Misspelling, SegmentKind};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::install::hex;
use crate::links::LinkFinding;
use crate::profile::Resolved;
use crate::project_root::ProjectRoot;
use crate::report::{DomainFinding, Finding};
use crate::variants::VariantFinding;
use crate::vocabulary::Vocabulary;
use crate::{Error, builtin, links, views};
#[cfg(test)]
use crate::{IoOperation, dictionary, engine};

const SCHEMA: &str = "spellotron-findings-v8";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const GUARD: &str = "cache.guard";
const STATE: &str = "state";
const USED: &str = "used";
const RECOUNT_RUNS: u32 = 64;

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheStats {
    pub hits: usize,
    pub misses: usize,
    pub writes: usize,
    pub corruptions: usize,
    pub evictions: usize,
}

/// Findings of unchanged files, kept between runs.
///
/// Each project root has its own shard directory of entries named by their key. Lookups and
/// stores touch only their own entry file and take no lock: an entry is published by renaming a
/// complete temporary file over it, and a damaged entry is removed when it is read. The byte
/// total is reconciled once per run by [`FindingsCache::finish`], under an exclusive lock that
/// only finishing runs contend for. A cache is opened for one run, so the link-target states it
/// remembers are never carried into another.
#[derive(Debug)]
pub(crate) struct FindingsCache {
    directory: Utf8PathBuf,
    shard: Utf8PathBuf,
    stats: CacheCounters,
    max_bytes: u64,
    written: AtomicU64,
    used: AtomicBool,
    temporaries: AtomicUsize,
    link_states: LinkStates,
}

/// The digest of each Markdown link target's state, taken the first time a run looks at it.
///
/// A hub document linked from many others is read and hashed once per run rather than once per
/// linking document. The run therefore keys every document by the targets as they were when it
/// first saw them; a result is still stored only if the targets are unchanged when its check
/// finishes, so an edit made during the run can cost a cache entry but never poison one.
#[derive(Debug, Default)]
pub(crate) struct LinkStates {
    states: Mutex<FxHashMap<Utf8PathBuf, [u8; 32]>>,
}

impl LinkStates {
    fn digest(&self, path: &Utf8Path) -> io::Result<[u8; 32]> {
        if let Some(digest) = self.states.lock().unwrap_or_else(PoisonError::into_inner).get(path) {
            return Ok(*digest);
        }

        let digest = path_state_digest(path)?;

        Ok(*self
            .states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_owned())
            .or_insert(digest))
    }
}

#[derive(Debug)]
pub(crate) enum Lookup {
    Hit(Vec<Finding>),
    Miss,
    Healed { message: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedFinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    finding: CachedDomainFinding,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "domain", content = "finding", rename_all = "kebab-case")]
enum CachedDomainFinding {
    Spelling(Misspelling),
    Link(LinkFinding),
    Variant(VariantFinding),
}

#[derive(Debug, Default)]
struct CacheCounters {
    hits: AtomicUsize,
    misses: AtomicUsize,
    writes: AtomicUsize,
    corruptions: AtomicUsize,
    evictions: AtomicUsize,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct CacheState {
    bytes: u64,
    runs: u32,
}

/// A stored file, ordered so that the least recently used project's oldest files come first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Stored {
    shard_used: SystemTime,
    modified: SystemTime,
    path: PathBuf,
    size: u64,
}

pub(crate) struct CacheKey {
    stable: Sha256,
    link_inputs: Vec<Utf8PathBuf>,
}

impl FindingsCache {
    /// The cache for the project at `root`, stored under the user cache directory `cache_directory`.
    pub(crate) fn open(cache_directory: &Utf8Path, root: &Utf8Path) -> Self {
        let directory = cache_directory.join("spellotron").join(SCHEMA);
        let shard = directory.join(hex(&Sha256::digest(root.as_str().as_bytes()).into()));
        Self::with_shard(directory, shard)
    }

    #[cfg(test)]
    pub(crate) fn in_directory(directory: Utf8PathBuf) -> Self {
        let shard = directory.join("shard");
        Self::with_shard(directory, shard)
    }

    fn with_shard(directory: Utf8PathBuf, shard: Utf8PathBuf) -> Self {
        Self {
            directory,
            shard,
            stats: CacheCounters::default(),
            max_bytes: MAX_BYTES,
            written: AtomicU64::new(0),
            used: AtomicBool::new(false),
            temporaries: AtomicUsize::new(0),
            link_states: LinkStates::default(),
        }
    }

    /// The state of each link target as this run first observed it.
    pub(crate) const fn link_states(&self) -> &LinkStates {
        &self.link_states
    }

    pub(crate) fn get(&self, key: &str) -> io::Result<Lookup> {
        self.get_with_cleanup(key, |_cache, path, expected| Self::remove_corrupt(path, expected))
    }

    fn get_with_cleanup(&self, key: &str, cleanup: impl FnOnce(&Self, &Utf8Path, &[u8]) -> io::Result<bool>) -> io::Result<Lookup> {
        self.used.store(true, Ordering::Relaxed);
        let path = self.entry_path(key);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !self.shard.is_file() && !self.directory.is_file() => {
                let _previous = self.stats.misses.fetch_add(1, Ordering::Relaxed);
                return Ok(Lookup::Miss);
            }
            Err(error) => return Err(error),
        };

        let parsed = serde_json::from_slice::<Vec<CachedFinding>>(&bytes).ok().and_then(entry_findings);

        let Some(findings) = parsed else {
            let removed = cleanup(self, &path, &bytes)?;
            let _previous = self.stats.misses.fetch_add(1, Ordering::Relaxed);
            let _previous = self.stats.corruptions.fetch_add(1, Ordering::Relaxed);
            return Ok(Lookup::Healed {
                message: if removed {
                    format!("removed corrupt findings cache entry {path}")
                } else {
                    format!("left concurrently replaced findings cache entry {path} intact")
                },
            });
        };

        let _previous = self.stats.hits.fetch_add(1, Ordering::Relaxed);
        Ok(Lookup::Hit(findings))
    }

    /// Publishes the findings for `key` by renaming a complete temporary file over the entry.
    ///
    /// Nothing is synced: an entry lost or damaged by a crash costs one re-check, because a
    /// damaged entry fails to decode and is removed when it is next read.
    pub(crate) fn put<'f>(&self, key: &str, findings: impl IntoIterator<Item = &'f Finding>) -> io::Result<()> {
        let entry: Vec<CachedFinding> = findings.into_iter().map(CachedFinding::from).collect();
        let bytes =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "serde_json serialization operates only on the owned CachedFinding representation, whose derived serializers have no fallible custom serializer, unsupported map keys, or non-finite numbers; the Err arm wrapped by panic_on_failure is not reachable absent allocation abort.")]
        serde_json::to_vec(&entry).map_err(io::Error::other)?;

        if bytes.len() > MAX_ENTRY_BYTES {
            return Ok(());
        }
        self.used.store(true, Ordering::Relaxed);
        fs::create_dir_all(&self.shard)?;
        let sequence = self.temporaries.fetch_add(1, Ordering::Relaxed);
        let temporary = self.shard.join(format!(".{key}.{}.{sequence}.tmp", process::id()));
        let published = write_new(&temporary, &bytes).and_then(|()| fs::rename(&temporary, self.entry_path(key)));
        if let Err(error) = published {
            let _ignored = fs::remove_file(&temporary);
            return Err(error);
        }

        let _previous = self.written.fetch_add(
            u64::try_from(bytes.len()).unwrap_or(
                // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "usize-to-u64 conversion cannot fail on the supported targets (pointer width <=64), so the unwrap_or fallback is unreachable.")]
                u64::MAX,
            ),
            Ordering::Relaxed,
        );
        let _previous = self.stats.writes.fetch_add(1, Ordering::Relaxed);

        Ok(())
    }

    /// Records that this project was used and keeps the whole cache within its byte bound.
    ///
    /// Runs once, after every lookup and store of a run. A run that stored nothing only marks its
    /// shard as recently used; otherwise the recorded byte total is advanced by what this run
    /// wrote. The total only over-counts, except for writes of runs that stopped before
    /// finishing, so the cache is listed again every [`RECOUNT_RUNS`] runs and whenever the total
    /// exceeds the bound; an excess is reduced to three quarters of the bound, least recently
    /// used projects first and oldest entries first within each.
    pub(crate) fn finish(&self) -> io::Result<()> {
        if !self.used.load(Ordering::Relaxed) {
            return Ok(());
        }
        mark_used(&self.shard.join(USED))?;
        let written = self.written.load(Ordering::Relaxed);
        if written == 0 {
            return Ok(());
        }

        let guard = File::options()
            .write(true)
            .create(true)
            .truncate(
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Nothing ever writes to the guard file, so it is always empty and truncating it changes nothing; opening it does not wait on a peer's lock.")]
                false,
            )
            .open(self.directory.join(GUARD))?;
        // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Locking a handle that was just opened for writing fails only for OS-level errors, which in-process tests cannot provoke; a peer's lock makes this call wait rather than fail.")]
        guard.lock()?;
        let estimate = self.read_state().filter(|state| state.runs < RECOUNT_RUNS).map(|state| CacheState {
            bytes: state.bytes.saturating_add(written),
            runs: state.runs + 1,
        });
        let state = match estimate {
            Some(state) if state.bytes <= self.max_bytes => state,
            Some(_) | None => {
                let (stored, actual) = self.scan()?;
                let bytes = if actual > self.max_bytes {
                    self.evict(stored, actual, &mut |path| fs::remove_file(path))?
                } else {
                    actual
                };
                CacheState { bytes, runs: 0 }
            }
        };

        self.write_state(&state)
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.stats.hits.load(Ordering::Relaxed),
            misses: self.stats.misses.load(Ordering::Relaxed),
            writes: self.stats.writes.load(Ordering::Relaxed),
            corruptions: self.stats.corruptions.load(Ordering::Relaxed),
            evictions: self.stats.evictions.load(Ordering::Relaxed),
        }
    }

    fn entry_path(&self, key: &str) -> Utf8PathBuf {
        self.shard.join(format!("{key}.json"))
    }

    fn remove_corrupt(path: &Utf8Path, expected: &[u8]) -> io::Result<bool> {
        Self::remove_corrupt_with(path, expected, || Ok(()), || ())
    }

    /// Removes the entry at `path` if it still holds the `expected` damaged bytes.
    ///
    /// A peer may have replaced the entry with a valid one since it was read; that replacement is
    /// kept. The two hooks run before the entry is re-read and before it is removed.
    fn remove_corrupt_with(
        path: &Utf8Path,
        expected: &[u8],
        before_revalidate: impl FnOnce() -> io::Result<()>,
        before_remove: impl FnOnce(),
    ) -> io::Result<bool> {
        before_revalidate()?;

        match fs::read(path) {
            Ok(current) if current != expected => return Ok(false),
            Ok(_current) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }

        before_remove();
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn state_path(&self) -> Utf8PathBuf {
        self.directory.join(STATE)
    }

    /// The recorded state, or `None` when it is absent or unreadable and the cache must be
    /// recounted.
    fn read_state(&self) -> Option<CacheState> {
        let bytes = fs::read(self.state_path()).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Replaces the recorded state. Callers hold the exclusive guard, so one temporary name
    /// suffices.
    fn write_state(&self, state: &CacheState) -> io::Result<()> {
        let encoded =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "CacheState holds only integer fields, whose derived serializers cannot fail; the Err arm wrapped by panic_on_failure is not reachable absent allocation abort.")]
        serde_json::to_vec(state).map_err(io::Error::other)?;
        let temporary = self.directory.join(format!("{STATE}.tmp"));
        fs::write(&temporary, encoded)?;
        fs::rename(&temporary, self.state_path())
    }

    /// Every stored file in every shard, and their total size.
    fn scan(&self) -> io::Result<(Vec<Stored>, u64)> {
        self.scan_with(&mut fs::DirEntry::metadata)
    }

    /// [`Self::scan`] with the per-entry metadata lookup supplied by the caller.
    ///
    /// Stores do not take the guard, so a peer may rename its temporary file or remove a corrupt
    /// entry after it was listed; such an entry is skipped rather than failing the scan.
    fn scan_with(&self, metadata_of: &mut dyn FnMut(&fs::DirEntry) -> io::Result<fs::Metadata>) -> io::Result<(Vec<Stored>, u64)> {
        let mut stored = Vec::new();
        let mut total = 0_u64;

        for shard in fs::read_dir(&self.directory)? {
            // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Directory iteration yields Err only for OS read failures while listing an opened directory, which in-process tests cannot provoke.")]
            let shard = shard?;
            // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "The file type of a listed cache directory entry fails only when the OS cannot stat it, which requires permission changes or a concurrent removal racing the scan.")]
            if !shard.file_type()?.is_dir() {
                continue;
            }
            let shard = shard.path();
            let shard_used = fs::metadata(shard.join(USED))
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);

            for entry in fs::read_dir(&shard)? {
                // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Directory iteration yields Err only for OS read failures while listing an opened directory, which in-process tests cannot provoke.")]
                let entry = entry?;
                if entry.file_name() == USED {
                    continue;
                }
                let metadata = match metadata_of(&entry) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if !metadata.is_file() {
                    continue;
                }
                total = total.saturating_add(metadata.len());
                stored.push(Stored {
                    shard_used,
                    modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    path: entry.path(),
                    size: metadata.len(),
                });
            }
        }

        Ok((stored, total))
    }

    /// Removes stored files, least recently used project and oldest file first, until `total`
    /// is at most three quarters of the bound, and returns the remaining total.
    ///
    /// Stopping well below the bound means the next several runs add entries without listing
    /// the cache again.
    fn evict(&self, mut stored: Vec<Stored>, mut total: u64, remove: &mut dyn FnMut(&Path) -> io::Result<()>) -> io::Result<u64> {
        let target = self.max_bytes / 4 * 3;
        stored.sort_unstable();

        for entry in stored {
            // #[gamma::skip(loop.break_to_continue, tag = "performance-only", reason = "Once the total is at the target it no longer changes, so every later entry also continues without being removed; stopping only avoids visiting them.")]
            if total <= target {
                break;
            }
            match remove(&entry.path) {
                Ok(()) => {
                    let _previous = self.stats.evictions.fetch_add(1, Ordering::Relaxed);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            total = total.saturating_sub(entry.size);
        }

        Ok(total)
    }
}

fn write_new(path: &Utf8Path, bytes: &[u8]) -> io::Result<()> {
    File::create_new(path)?.write_all(bytes)
}

/// Stamps the shard's marker with the current time; a shard that was never created has nothing to
/// mark.
fn mark_used(path: &Utf8Path) -> io::Result<()> {
    let marker = match File::options()
        .write(true)
        .create(true)
        .truncate(
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "The marker's contents are never read: only its modification time, set just below, is used, and listing skips it by name.")]
            false,
        )
        .open(path)
    {
        Ok(marker) => marker,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    marker.set_modified(SystemTime::now())
}

impl From<&Finding> for CachedFinding {
    fn from(finding: &Finding) -> Self {
        Self {
            kind: finding.segment_kind().map(|kind| kind.name().to_owned()),
            finding: match finding.domain() {
                DomainFinding::Spelling(domain) => CachedDomainFinding::Spelling(domain.clone()),
                DomainFinding::Link(domain) => CachedDomainFinding::Link(domain.clone()),
                DomainFinding::Variant(domain) => CachedDomainFinding::Variant(domain.clone()),
            },
        }
    }
}

fn entry_findings(entry: Vec<CachedFinding>) -> Option<Vec<Finding>> {
    entry
        .into_iter()
        .map(|finding| {
            let kind = match finding.kind {
                Some(name) => Some(segment_kind(&name)?),
                None => None,
            };
            let domain = match finding.finding {
                CachedDomainFinding::Spelling(domain) => DomainFinding::Spelling(domain),
                CachedDomainFinding::Link(domain) => DomainFinding::Link(domain),
                CachedDomainFinding::Variant(domain) => DomainFinding::Variant(domain),
            };
            let valid = matches!(
                (&domain, kind),
                (DomainFinding::Spelling(_) | DomainFinding::Variant(_), Some(_)) | (DomainFinding::Link(_), None)
            );
            if !valid {
                return None;
            }

            Some(Finding::from_domain(kind, domain))
        })
        .collect()
}

fn segment_kind(name: &str) -> Option<SegmentKind> {
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Each kind has a distinct name, so find returns the unique match regardless of the order the kinds are searched in.")]
    [
        SegmentKind::Comment,
        SegmentKind::DocComment,
        SegmentKind::StringLiteral,
        SegmentKind::Prose,
        SegmentKind::Identifier,
        SegmentKind::FileName,
    ]
    .into_iter()
    .find(|kind| kind.name() == name)
}

#[cfg(test)]
pub(crate) fn checker_fingerprint(config: &Config, root: &Utf8Path) -> Result<[u8; 32], Error> {
    checker_fingerprint_with(config, root, &mut hash_file)
}
#[derive(Debug)]
pub(crate) struct CheckerFingerprint {
    hash: Sha256,
}

impl CheckerFingerprint {
    pub(crate) fn new(config: &Config) -> Result<Self, Error> {
        let mut hash = Sha256::new();
        feed(&mut hash, SCHEMA.as_bytes());
        feed(&mut hash, env!("CARGO_PKG_VERSION").as_bytes());
        for version in ANALYSIS_VERSIONS {
            feed(&mut hash, version.as_bytes());
        }
        feed_memory_inputs(&mut hash, config)?;

        Ok(Self { hash })
    }

    pub(crate) fn observe(&mut self, path: &Utf8Path, bytes: &[u8]) {
        hash_observed_input(&mut self.hash, path, bytes);
    }

    pub(crate) fn finish(self) -> [u8; 32] {
        self.hash.finalize().into()
    }
}

/// The identity of the running executable: a digest of its contents.
///
/// Package versions do not pin the rest of the dependency graph: `cargo install` without `--locked`
/// can build the same release against a newer dictionary engine or parser that answers differently,
/// so keying on the contents of the executable keeps one build's findings from being served to another.
/// A rebuild that changes nothing only costs a cold cache.
// #[gamma::skip(tag = "cross-version-boundary", reason = "The executable's identity is fixed for the process; distinguishing a changed identity requires comparing caches across separately built executables.")]
fn build_identity() -> &'static [u8; 32] {
    static IDENTITY: OnceLock<[u8; 32]> = OnceLock::new();
    IDENTITY.get_or_init(|| identity_or_nonce(env::current_exe().and_then(|executable| file_digest(&executable))))
}

/// The identity, or when the executable cannot be read, a value no other process produces, so that
/// nothing another build cached is ever trusted.
fn identity_or_nonce(identity: io::Result<[u8; 32]>) -> [u8; 32] {
    identity.unwrap_or_else(|_unreadable| {
        let mut nonce = Sha256::new();
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Each process computes the nonce once; its id already sets it apart from every live process and the clock from every earlier one, so the random keys are redundant.")]
        nonce.update(RandomState::new().build_hasher().finish().to_le_bytes());
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Each process computes the nonce once; its random hasher keys and the clock already set it apart from every other process, so the id is redundant.")]
        nonce.update(process::id().to_le_bytes());
        // #[gamma::skip(stmt.delete_call, literal.int_increment, tag = "equivalent", reason = "Each process computes the nonce once; its random hasher keys and id already set it apart from every other process, so the clock is redundant, and the fallback for a clock before 1970 is any constant.")]
        nonce.update(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos())
                .to_le_bytes(),
        );
        nonce.finalize().into()
    })
}

/// A digest of a file's contents.
fn file_digest(path: &Path) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    feed_contents(&mut hash, &mut File::open(path)?)?;
    Ok(hash.finalize().into())
}

/// Folds in-memory inputs into `hash` first, in a fixed order, so fingerprints stay deterministic.
///
/// Compile-time inputs are fed as digests remembered for the process, so a fingerprint does not
/// re-hash megabytes of bundled text. The embedded dictionary is observed separately; only domain
/// vocabularies and the English correction corpus are fed here.
fn feed_memory_inputs(hash: &mut Sha256, config: &Config) -> Result<(), Error> {
    for name in &config.domain_vocabularies {
        let words = builtin::list(name).ok_or_else(|| unknown_vocabulary_error(name))?;
        feed(hash, &builtin::static_digest(words));
    }

    if let Some(locales) = builtin::english_correction_locales(config) {
        feed(hash, &builtin::english_correction_digest(&locales));
    }

    Ok(())
}

fn unknown_vocabulary_error(name: &str) -> Error {
    Error::Setting {
        key: String::from("vocabulary.domain-vocabularies"),
        detail: format!(
            "`{name}` is not a domain vocabulary; the available vocabularies are {}",
            builtin::names().join(", ")
        ),
    }
}

fn hash_observed_input(hash: &mut Sha256, path: &Utf8Path, bytes: &[u8]) {
    feed(hash, path.as_str().as_bytes());
    hash.update(bytes);
    feed_usize(hash, bytes.len());
}

#[cfg(test)]
fn checker_fingerprint_with(
    config: &Config,
    root: &Utf8Path,
    hash_input: &mut dyn FnMut(&mut Sha256, &Utf8Path) -> io::Result<()>,
) -> Result<[u8; 32], Error> {
    let mut hash = Sha256::new();
    feed(&mut hash, SCHEMA.as_bytes());
    feed(&mut hash, env!("CARGO_PKG_VERSION").as_bytes());
    for version in ANALYSIS_VERSIONS {
        feed(&mut hash, version.as_bytes());
    }
    feed_memory_inputs(&mut hash, config)?;

    let explicit = engine::resolved_paths(&config.search_paths, root);
    for language in &config.languages {
        let sources = dictionary::collect_sources(
            language,
            &explicit,
            config.use_builtin_english_dictionary,
            config.use_system_dictionaries,
        );
        if sources.is_empty() {
            return Err(Error::DictionaryNotFound {
                language: language.clone(),
                searched: explicit,
            });
        }
        for source in &sources {
            if let Some(files) = source.dictionary_files() {
                hash_config_input(&mut hash, &files.aff, hash_input)?;
                hash_config_input(&mut hash, &files.dic, hash_input)?;
            } else {
                let (path, digest) = dictionary::embedded_observation(source).expect("a source with no files is embedded");
                hash_observed_input(&mut hash, &path, &digest);
            }
        }
    }

    for path in engine::resolved_paths(&config.word_files, root) {
        hash_config_input(&mut hash, &path, hash_input)?;
    }

    for path in engine::resolved_paths(&config.correction_files, root) {
        hash_config_input(&mut hash, &path, hash_input)?;
    }

    Ok(hash.finalize().into())
}

#[cfg(test)]
fn hash_config_input(
    hash: &mut Sha256,
    path: &Utf8Path,
    hash_input: &mut dyn FnMut(&mut Sha256, &Utf8Path) -> io::Result<()>,
) -> Result<(), Error> {
    match hash_input(hash, path) {
        Ok(()) => Ok(()),
        Err(source) => Err(Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        }),
    }
}

pub(crate) fn resolved_fingerprint(config: &Config, input_fingerprint: [u8; 32]) -> [u8; 32] {
    let mut hash = Sha256::new();
    feed(&mut hash, &input_fingerprint);
    hash_config(&mut hash, config);
    hash.finalize().into()
}

pub(crate) fn vocabulary_fingerprint(vocabulary: &Vocabulary) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash_vocabulary(&mut hash, vocabulary);
    hash.finalize().into()
}

impl CacheKey {
    pub(crate) fn new(
        root: &Utf8Path,
        resolved: &Resolved,
        path: &Utf8Path,
        source: &str,
        language: Language,
        vocabulary: Option<&Vocabulary>,
    ) -> io::Result<Self> {
        let mut stable = Sha256::new();
        // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "SCHEMA already selects the production cache directory, so entries of another schema are never read. Omitting its additional private hash prefix changes opaque file keys but not same-build identity; a constant expected digest would only pin implementation encoding.")]
        feed(&mut stable, SCHEMA.as_bytes());
        // #[gamma::skip(stmt.delete_call, tag = "cross-version-boundary", reason = "The package-version hash prefix separates application releases; distinguishing its omission requires cache comparison across separately compiled versions.")]
        // #[gamma::skip(call.replace_with_default, tag = "cross-version-boundary", reason = "The package-version hash prefix separates application releases; distinguishing its omission requires cache comparison across separately compiled versions.")]
        feed(&mut stable, env!("CARGO_PKG_VERSION").as_bytes());
        for version in ANALYSIS_VERSIONS {
            // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "cross-version-boundary", reason = "The analysis crate versions are build-time constants; distinguishing their omission requires comparing caches across separately compiled versions.")]
            feed(&mut stable, version.as_bytes());
        }
        // Only a run that reads or writes the cache pays for hashing the executable; an editor
        // session or a one-off question never does.
        // #[gamma::skip(tag = "cross-version-boundary", reason = "The executable's identity is fixed for the process; distinguishing its omission requires comparing caches across separately built executables.")]
        feed(&mut stable, build_identity());
        feed(&mut stable, root.as_str().as_bytes());
        feed(&mut stable, path.as_str().as_bytes());
        feed(&mut stable, language.name().as_bytes());
        feed(&mut stable, source.as_bytes());
        feed(&mut stable, &resolved.cache_fingerprint());
        if let Some(vocabulary) = vocabulary {
            feed(&mut stable, &vocabulary.cache_fingerprint());
        }

        let link_inputs = if resolved.config.markdown_links && language == Language::Markdown {
            if let Some(project_root) = resolved.project_root() {
                links::cache_inputs(project_root, path, source)
            } else {
                links::cache_inputs(&ProjectRoot::new(root).map_err(io::Error::other)?, path, source)
            }
        } else {
            Vec::new()
        };

        Ok(Self { stable, link_inputs })
    }

    /// The key, with each link target in its current state, or in the state `remembered` first
    /// recorded for it this run.
    pub(crate) fn current(&self, remembered: Option<&LinkStates>) -> io::Result<String> {
        let mut hash = self.stable.clone();
        for input in &self.link_inputs {
            let digest = match remembered {
                Some(states) => states.digest(input)?,
                None => path_state_digest(input)?,
            };
            feed(&mut hash, &digest);
        }
        Ok(hex(&hash.finalize().into()))
    }
}

fn path_state_digest(path: &Utf8Path) -> io::Result<[u8; 32]> {
    let mut hash = Sha256::new();
    hash_path_state(&mut hash, path)?;
    Ok(hash.finalize().into())
}

#[cfg(test)]
pub(crate) fn key(
    root: &Utf8Path,
    resolved: &Resolved,
    path: &Utf8Path,
    source: &str,
    language: Language,
    vocabulary: Option<&Vocabulary>,
) -> io::Result<String> {
    CacheKey::new(root, resolved, path, source, language, vocabulary)?.current(None)
}

/// Feeds every resolved setting. The pattern below names each field, so a new setting cannot be
/// added without deciding how it reaches the key.
fn hash_config(hash: &mut Sha256, config: &Config) {
    let Config {
        languages,
        search_paths,
        use_builtin_english_dictionary,
        use_system_dictionaries,
        correction_files,
        corrections,
        domain_vocabularies,
        replacement_files,
        replacements,
        forbidden_files,
        forbidden,
        use_builtin_english_corrections,
        word_files,
        words,
        include,
        exclude,
        respect_gitignore,
        visit_hidden,
        syntax,
        segments,
        min_length,
        skip_acronyms,
        skip_words_with_digits,
        split_identifiers,
        max_suggestions,
        skip_patterns,
        markdown_links,
        report_english_variants,
        sic_suppression,
        views,
    } = config;
    feed_strings(hash, languages);
    feed_paths(hash, search_paths);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *use_builtin_english_dictionary);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *use_system_dictionaries);
    feed_paths(hash, word_files);
    feed_strings(hash, domain_vocabularies);
    feed_strings(hash, words);
    feed_correction_map(hash, corrections);
    feed_paths(hash, replacement_files);
    for (word, replacement) in replacements {
        feed(hash, word.as_bytes());
        feed(hash, replacement.as_bytes());
    }
    feed_paths(hash, forbidden_files);
    for word in forbidden {
        feed(hash, word.as_bytes());
    }
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *use_builtin_english_corrections);
    feed_paths(hash, correction_files);
    feed_strings(hash, include);
    feed_strings(hash, exclude);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *respect_gitignore);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *visit_hidden);
    for (pattern, language) in syntax {
        feed(hash, pattern.as_bytes());
        feed(hash, language.as_bytes());
    }
    for segment in segments {
        feed(hash, segment.name().as_bytes());
    }
    feed_usize(hash, *min_length);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *skip_acronyms);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *skip_words_with_digits);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *split_identifiers);
    feed_usize(hash, *max_suggestions);
    feed_strings(hash, skip_patterns);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *markdown_links);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *report_english_variants);
    // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
    feed_bool(hash, *sic_suppression);
    hash_views(hash, views);
}

/// Feeds the resolved views so that changing a view's globs, format, or any select invalidates the
/// findings cached for the files it governs.
fn hash_views(hash: &mut Sha256, views: &[views::ViewRule]) {
    // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "The views are the last fields hashed before the digest is finalized, and each view's patterns, format, and selects are counted and length-framed, so the view list decodes uniquely from the hashed suffix without its count.")]
    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Adding one to the framed view count is a bijection on the count, so distinct view lists still hash differently and equal ones still hash equally.")]
    feed_usize(hash, views.len());
    for view in views {
        feed_strings(hash, view.patterns());
        feed(
            hash,
            view.format()
                .map_or(
                    // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "No view format is named xyzzy, so the absent-format marker stays distinct from every format name whether it is empty or xyzzy.")]
                    "",
                    views::ViewFormat::name,
                )
                .as_bytes(),
        );
        feed_usize(hash, view.selects().len());
        for select in view.selects() {
            feed(hash, select.path().as_bytes());
            feed(hash, select.kind_name().as_bytes());
            // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Negating the markdown flag before it is framed is a bijection on its value, so configurations that differ in this flag still hash differently and equal ones still hash equally.")]
            feed_bool(hash, select.markdown());
        }
    }
}

fn hash_vocabulary(hash: &mut Sha256, vocabulary: &Vocabulary) {
    let mut usages: Vec<_> = vocabulary.usages().iter().collect();
    usages.sort_unstable_by(|left, right| left.0.cmp(right.0));

    for (word, usage) in usages {
        feed(hash, word.as_bytes());
        feed_usize(hash, usage.count);
        feed(hash, usage.first.path.as_str().as_bytes());
        feed_usize(hash, usage.first.line);
    }
}

/// What a dependency path was when its state was hashed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    Missing,
    File,
    Directory,
    Other,
}

fn hash_path_state(hash: &mut Sha256, path: &Utf8Path) -> io::Result<()> {
    let kind = match fs::metadata(path) {
        Ok(metadata) => path_kind(&metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => PathKind::Missing,
        Err(error) => return Err(error),
    };

    hash_path_kind(hash, path, kind)
}

fn path_kind(metadata: &fs::Metadata) -> PathKind {
    if metadata.is_file() {
        return PathKind::File;
    }
    // #[gamma::skip(cond.always_true, tag = "native-boundary", reason = "Taking the directory branch only differs for a path that is neither a file nor a directory; Windows offers no in-process way to create one, and the Unix socket test covers it on Unix.")]
    if metadata.is_dir() {
        return PathKind::Directory;
    }
    PathKind::Other
}

fn hash_path_kind(hash: &mut Sha256, path: &Utf8Path, kind: PathKind) -> io::Result<()> {
    feed(hash, path.as_str().as_bytes());

    match kind {
        PathKind::Missing => {
            // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "The dependency path is independently length-framed before state hashing. Removing the missing tag changes opaque digest bytes, but does not collapse missing paths or existing file/directory states, which contribute their own distinct tags and contents.")]
            feed(hash, b"missing");
        }
        PathKind::File => {
            // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "hash_file immediately re-feeds the length-framed absolute dependency path, which can never equal the missing, directory, or other tag that starts every other state of the same path, so file states stay distinct without this tag.")]
            feed(hash, b"file");
            return hash_file(hash, path);
        }
        PathKind::Directory => {
            feed(hash, b"directory");
            // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Listing a directory whose metadata was just read fails only for OS permission changes or a concurrent removal racing the hash.")]
            let names = fs::read_dir(path.as_std_path())?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            feed_directory_names(hash, names);
        }
        PathKind::Other => {
            // #[gamma::skip(call.replace_with_default, stmt.delete_call, tag = "equivalent", reason = "The other state is otherwise only the length-framed absolute path; omitting its tag cannot make it equal a missing, file, or directory state, which add a tag or re-feed the path, nor shift into the next dependency, whose absolute path never equals a state tag.")]
            feed(hash, b"other");
        }
    }

    Ok(())
}

/// Feeds a directory's entry names in sorted order, since enumeration order is filesystem-defined.
fn feed_directory_names(hash: &mut Sha256, mut names: Vec<OsString>) {
    names.sort_unstable();
    for name in names {
        feed(hash, name.to_string_lossy().as_bytes());
    }
}

fn hash_file(hash: &mut Sha256, path: &Utf8Path) -> io::Result<()> {
    feed(hash, path.as_str().as_bytes());
    let mut file = File::open(path)?;
    feed_contents(hash, &mut file)?;

    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Metadata for a file handle that was just opened and read fails only for OS-level handle or device errors.")]
    // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "u64 to usize conversion cannot fail on the supported 64-bit targets, so the usize::MAX fallback is unreachable.")]
    feed_usize(hash, usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX));
    Ok(())
}

/// Folds everything `file` holds into `hash`.
fn feed_contents(hash: &mut Sha256, file: &mut File) -> io::Result<()> {
    let mut buffer = [
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Only the prefix that read overwrites is hashed, so the buffer's initial fill value is never observed.")]
        0u8;
        16 * 1024
    ];

    loop {
        let read = file.read(&mut buffer)?;
        // #[gamma::skip(cond.always_false, literal.int_increment, loop.break_to_continue, loop.delete_break, tag = "timeout", reason = "Without the end-of-file exit the loop keeps calling read, which returns zero forever, so the hash never terminates.")]
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }

    Ok(())
}

fn feed_strings(hash: &mut Sha256, values: &[String]) {
    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Adding one to the framed count is a bijection on the count, so distinct sequences still hash differently and equal ones still hash equally.")]
    feed_usize(hash, values.len());

    for value in values {
        feed(hash, value.as_bytes());
    }
}

fn feed_correction_map(hash: &mut Sha256, values: &BTreeMap<String, Vec<String>>) {
    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Adding one to the framed count is a bijection on the count, so distinct sequences still hash differently and equal ones still hash equally.")]
    feed_usize(hash, values.len());

    for (word, corrections) in values {
        feed(hash, word.as_bytes());
        feed_strings(hash, corrections);
    }
}

fn feed_paths(hash: &mut Sha256, values: &[Utf8PathBuf]) {
    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "Adding one to the framed count is a bijection on the count, so distinct sequences still hash differently and equal ones still hash equally.")]
    feed_usize(hash, values.len());

    for value in values {
        feed(hash, value.as_str().as_bytes());
    }
}

fn feed_bool(hash: &mut Sha256, value: bool) {
    feed(hash, &[u8::from(value)]);
}

fn feed_usize(hash: &mut Sha256, value: usize) {
    feed(hash, &value.to_le_bytes());
}

fn feed(hash: &mut Sha256, value: &[u8]) {
    hash.update(value.len().to_le_bytes());
    hash.update(value);
}

#[cfg(test)]
mod tests {
    use core::slice::from_ref;
    use core::sync::atomic::Ordering;
    use core::time::Duration;
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::time::SystemTime;
    use std::{fs, io, process, thread};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Dictionary, Language, Misspelling, Policy, SegmentKind, Span, WordChecker};
    use compact_str::CompactString;
    use rustc_hash::FxBuildHasher;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    use super::{
        CacheKey, CacheState, CachedFinding, CheckerFingerprint, FindingsCache, GUARD, LinkStates, Lookup, PathKind, SCHEMA, STATE, Stored,
        USED, checker_fingerprint, checker_fingerprint_with, feed_directory_names, file_digest, hash_file, hash_path_kind, hash_path_state,
        key, resolved_fingerprint, vocabulary_fingerprint,
    };
    use crate::config::Config;
    use crate::config::raw::{RawSelect, RawView};
    use crate::links::LinkFinding;
    use crate::profile::{Fixed, Profile as _, Resolved};
    use crate::report::Finding;
    use crate::variants::VariantFinding;
    use crate::views::ViewRule;
    use crate::vocabulary::{Origin, Usage, Vocabulary, WordCounts};
    use crate::{Error, IoOperation, builtin};

    fn cache() -> (TempDir, FindingsCache) {
        let guard = TempDir::new().expect("temporary directory");
        let path = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        (guard, FindingsCache::in_directory(path))
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn size(path: &Utf8Path) -> u64 {
        fs::metadata(path).expect("the test entry exists").len()
    }

    fn finding(word: &str) -> Finding {
        Finding::spelling(SegmentKind::Comment, Misspelling::new(word, Span::new(0, word.len()), &[]))
    }

    fn resolved(config: Config) -> (Fixed, std::sync::Arc<Resolved>) {
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "2\nthe\nword\n").expect("dictionary"),
            Policy::default(),
        );
        let profile = Fixed::new(config, checker);
        let resolved = profile.for_path(Utf8Path::new("source.rs")).expect("resolved");

        (profile, resolved)
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn assert_hit(lookup: &Lookup) {
        assert!(matches!(lookup, Lookup::Hit(_)));
    }

    #[test]
    fn regression_a_replaced_executable_gets_a_new_identity() {
        let fixtures = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let identity = |name: &str| super::file_digest(fixtures.join(name).as_std_path()).expect("the fixture is readable");

        assert_eq!(identity("variants/catalogue.txt"), identity("variants/catalogue.txt"));
        // Equal lengths, so only the contents can tell these apart.
        assert_ne!(identity("variants/catalogue.txt"), identity("fix/en_US.aff"));
        assert_eq!(
            super::build_identity(),
            &super::file_digest(&std::env::current_exe().expect("the test executable")).expect("readable"),
            "the identity is the running executable's contents"
        );
    }

    #[test]
    fn regression_an_unreadable_executable_matches_no_other_process() {
        let unreadable = || super::identity_or_nonce(Err(io::Error::from(io::ErrorKind::NotFound)));

        assert_ne!(unreadable(), unreadable());
        assert_ne!(unreadable(), super::identity_or_nonce(Ok([0; 32])));
    }

    #[test]
    fn entries_round_trip_without_changing_findings() {
        let (_guard, cache) = cache();
        let expected = vec![
            finding("wrold"),
            Finding::link(LinkFinding::missing_target(
                "docs/MANUAL.md",
                Span::new(4, 18),
                vec![String::from("docs/manual.md")],
            )),
            Finding::variant(
                SegmentKind::Comment,
                VariantFinding::new("catalogue", Span::new(20, 29), "catalog", String::from("project evidence")),
            ),
        ];

        cache.put("abc", &expected).expect("cached");
        let lookup = cache.get("abc").expect("read");
        assert!(matches!(&lookup, Lookup::Hit(found) if found == &expected));
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().writes, 1);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn independent_entries_can_be_read_concurrently_without_changing_statistics() {
        let (_guard, cache) = cache();
        let cache = Arc::new(cache);
        for index in 0..16 {
            cache.put(&format!("{index:064x}"), &[finding("wrold")]).expect("cached");
        }
        let barrier = Arc::new(Barrier::new(8));

        thread::scope(|scope| {
            for worker in 0..8 {
                let cache = Arc::clone(&cache);
                let barrier = Arc::clone(&barrier);
                let _worker = scope.spawn(move || {
                    let _wait = barrier.wait();
                    for round in 0..64 {
                        let key = format!("{:064x}", (worker + round) % 16);
                        assert_hit(&cache.get(&key).expect("read"));
                    }
                });
            }
        });

        assert_eq!(cache.stats().hits, 8 * 64);
        assert_eq!(cache.stats().misses, 0);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn separate_cache_handles_write_and_finish_concurrently_and_record_the_exact_total() {
        let (_guard, initial) = cache();
        let directory = initial.directory;
        let first = Arc::new(FindingsCache::in_directory(directory.clone()));
        let second = Arc::new(FindingsCache::in_directory(directory));
        let barrier = Arc::new(Barrier::new(2));

        thread::scope(|scope| {
            for (offset, cache) in [(0, Arc::clone(&first)), (32, Arc::clone(&second))] {
                let barrier = Arc::clone(&barrier);
                let _worker = scope.spawn(move || {
                    let _wait = barrier.wait();
                    for index in offset..offset + 32 {
                        cache.put(&format!("{index:064x}"), &[finding("wrold")]).expect("cached");
                    }
                    cache.finish().expect("finished");
                });
            }
        });

        let (stored, total) = first.scan().expect("listed");
        assert_eq!(stored.len(), 64);
        let recorded = first.read_state().expect("recorded");
        assert!(recorded.bytes >= total, "the recorded total never under-counts finished writes");
        for index in 0..64 {
            assert_hit(&first.get(&format!("{index:064x}")).expect("read"));
        }
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn readers_never_observe_partial_entries_while_a_writer_replaces_them() {
        let (_guard, cache) = cache();
        let cache = Arc::new(cache);
        let key = "a".repeat(64);
        cache.put(&key, &[finding("first")]).expect("initial entry");
        let barrier = Arc::new(Barrier::new(5));

        thread::scope(|scope| {
            let writer_cache = Arc::clone(&cache);
            let writer_key = key.clone();
            let writer_barrier = Arc::clone(&barrier);
            let _writer = scope.spawn(move || {
                let _wait = writer_barrier.wait();
                for index in 0..32 {
                    writer_cache
                        .put(&writer_key, &[finding(&format!("word{index}"))])
                        .expect("replacement");
                }
            });

            for _reader in 0..4 {
                let cache = Arc::clone(&cache);
                let key = key.clone();
                let barrier = Arc::clone(&barrier);
                let _reader = scope.spawn(move || {
                    let _wait = barrier.wait();
                    for _round in 0..128 {
                        assert_hit(&cache.get(&key).expect("read"));
                    }
                });
            }
        });

        assert_eq!(cache.stats().corruptions, 0);
    }

    #[test]
    fn entries_are_bare_arrays_that_tag_each_domain_explicitly() {
        let (_guard, cache) = cache();
        cache.put("abc", &[finding("wrold")]).expect("cached");

        let value: Value = serde_json::from_slice(&fs::read(cache.entry_path("abc")).expect("entry")).expect("JSON");

        assert_eq!(value.as_array().map(Vec::len), Some(1));
        assert_eq!(value[0]["kind"], "comment");
        assert_eq!(value[0]["finding"]["domain"], "spelling");
        assert!(value[0].get("misspelling").is_none());
    }

    #[test]
    fn a_v1_core_misspelling_entry_is_rejected_instead_of_reinterpreted() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("legacy");
        let legacy = serde_json::json!([{
            "kind": "comment",
            "misspelling": Misspelling::new("wrold", Span::new(0, 5), &[])
        }]);
        fs::write(&path, serde_json::to_vec(&legacy).expect("serialized")).expect("legacy entry");

        let lookup = cache.get("legacy").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
    }

    #[test]
    fn corruption_is_removed_and_counted_before_it_can_be_served() {
        let (_guard, cache) = cache();
        let path = cache.entry_path("broken");
        cache.put("broken", &[finding("wrold")]).expect("cached");
        fs::write(&path, "{not json").expect("corrupted");

        let lookup = cache.get("broken").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
        assert_eq!(cache.stats().corruptions, 1);
        assert_eq!(cache.stats().misses, 1);
        cache.put("after", &[finding("wrold")]).expect("cache remains writable");
    }

    #[test]
    fn a_taken_temporary_name_fails_that_store_and_the_next_store_takes_the_next_name() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        for sequence in 0..2 {
            fs::create_dir(cache.shard.join(format!(".k.{}.{sequence}.tmp", process::id()))).expect("a directory takes the temporary name");
        }

        cache.put("k", &[finding("wrold")]).expect_err("the first temporary name is taken");
        cache.put("k", &[finding("wrold")]).expect_err("the second temporary name is taken");
        cache.put("k", &[finding("wrold")]).expect("the third temporary name is free");

        assert_hit(&cache.get("k").expect("read"));
    }

    #[test]
    fn a_failed_entry_write_leaves_no_temporary_and_counts_nothing() {
        let (_guard, cache) = cache();
        cache.put("first", &[finding("wrold")]).expect("cached");
        let written = cache.written.load(Ordering::Relaxed);
        let blocked = cache.entry_path("blocked");
        fs::create_dir(&blocked).expect("a directory blocks the entry path");

        let error = cache
            .put("blocked", &[finding("wrold")])
            .expect_err("a file cannot replace a directory");

        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput
        ));
        assert_eq!(file_names(&cache.shard), ["blocked.json", "first.json"]);
        assert_eq!(cache.written.load(Ordering::Relaxed), written);
        assert_eq!(cache.stats().writes, 1);
    }

    #[test]
    fn a_missing_shard_is_a_miss_but_a_file_in_place_of_the_cache_is_an_error() {
        let (_guard, cache) = cache();
        assert!(matches!(cache.get("absent").expect("no shard yet"), Lookup::Miss));
        assert_eq!(cache.stats().misses, 1);

        fs::write(&cache.shard, b"").expect("a file where the shard belongs");
        let _error = cache.get("absent").expect_err("the shard is a file");

        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn finishing_an_unused_cache_touches_nothing() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");

        cache.finish().expect("nothing to do");

        assert_eq!(file_names(&cache.directory), ["shard"]);
        assert_eq!(file_names(&cache.shard), Vec::<String>::new());
    }

    #[test]
    fn finishing_after_a_miss_without_a_shard_creates_nothing() {
        let (_guard, cache) = cache();
        assert!(matches!(cache.get("absent").expect("no shard yet"), Lookup::Miss));

        cache.finish().expect("a shard that was never created has nothing to mark");

        assert_eq!(file_names(&cache.directory), Vec::<String>::new());
    }

    #[test]
    fn finishing_reports_each_file_it_cannot_write() {
        for blocked in [format!("shard/{USED}"), String::from(GUARD), format!("{STATE}.tmp")] {
            let (_guard, cache) = cache();
            cache.put("one", &[finding("wrold")]).expect("cached");
            fs::create_dir(cache.directory.join(&blocked)).expect("a directory where the file belongs");

            cache.finish().expect_err(&blocked);
        }
    }

    #[test]
    fn finishing_without_writes_only_marks_the_shard_as_used() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        write_entry(&cache.shard.join(USED), Some(at(1_000_000_000)));

        assert!(matches!(cache.get("absent").expect("lookup"), Lookup::Miss));
        cache.finish().expect("marked");

        let marked = fs::metadata(cache.shard.join(USED))
            .and_then(|metadata| metadata.modified())
            .expect("marker");
        assert!(marked > at(1_000_000_000));
        assert_eq!(file_names(&cache.directory), ["shard"]);
    }

    #[test]
    fn finishing_records_the_exact_total_and_then_advances_it_without_listing() {
        let (_guard, cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        cache.finish().expect("finished");
        let first = size(&cache.entry_path("one"));
        assert_eq!(cache.read_state(), Some(CacheState { bytes: first, runs: 0 }));

        fs::write(cache.shard.join("unlisted.json"), b"not counted until the next listing").expect("stray file");
        let later = FindingsCache::in_directory(cache.directory);
        later.put("two", &[finding("world")]).expect("cached");
        later.finish().expect("finished");

        let second = size(&later.entry_path("two"));
        assert_eq!(
            later.read_state(),
            Some(CacheState {
                bytes: first + second,
                runs: 1
            })
        );
    }

    #[test]
    fn finishing_recounts_after_the_recount_interval() {
        let (_guard, cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        fs::write(cache.directory.join(STATE), br#"{"bytes":1,"runs":64}"#).expect("state at the interval");

        cache.finish().expect("finished");

        let bytes = size(&cache.entry_path("one"));
        assert_eq!(cache.read_state(), Some(CacheState { bytes, runs: 0 }));
    }

    #[test]
    fn finishing_recounts_a_missing_or_unreadable_state() {
        let (_guard, cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        fs::write(cache.directory.join(STATE), b"{not json").expect("damaged state");

        cache.finish().expect("finished");

        let bytes = size(&cache.entry_path("one"));
        assert_eq!(cache.read_state(), Some(CacheState { bytes, runs: 0 }));
    }

    #[test]
    fn finishing_recounts_an_estimate_over_the_bound_without_evicting_what_fits() {
        let (_guard, mut cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        let bytes = size(&cache.entry_path("one"));
        cache.max_bytes = bytes;
        fs::write(cache.directory.join(STATE), br#"{"bytes":1,"runs":0}"#).expect("an over-counted state");

        cache.finish().expect("finished");

        assert_eq!(cache.read_state(), Some(CacheState { bytes, runs: 0 }));
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn finishing_an_estimate_exactly_at_the_bound_does_not_list_the_cache() {
        let (_guard, mut cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        let bytes = size(&cache.entry_path("one"));
        cache.max_bytes = bytes + 10;
        fs::write(cache.directory.join(STATE), br#"{"bytes":10,"runs":0}"#).expect("state");

        cache.finish().expect("finished");

        assert_eq!(
            cache.read_state(),
            Some(CacheState {
                bytes: bytes + 10,
                runs: 1
            })
        );
    }

    #[test]
    fn finishing_over_the_bound_evicts_the_least_recently_used_project_first() {
        let (_guard, mut cache) = cache();
        cache.put("current", &[finding("wrold")]).expect("cached");
        let current = size(&cache.entry_path("current"));
        let stale = cache.directory.join("stale");
        fs::create_dir_all(&stale).expect("stale shard");
        let large = vec![b'x'; usize::try_from(current * 3).expect("a test entry is small")];
        for name in ["a.json", "b.json"] {
            fs::write(stale.join(name), &large).expect("stale entry");
        }
        write_entry(&stale.join(USED), Some(at(1_000_000_000)));
        cache.max_bytes = current * 4;

        cache.finish().expect("finished");

        assert_eq!(file_names(&stale), [USED]);
        assert_eq!(file_names(&cache.shard), ["current.json", USED]);
        assert_eq!(cache.read_state(), Some(CacheState { bytes: current, runs: 0 }));
        assert_eq!(cache.stats().evictions, 2);
    }

    #[test]
    fn a_state_that_cannot_be_replaced_fails_finishing() {
        let (_guard, cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        fs::create_dir(cache.directory.join(STATE)).expect("a directory where the state belongs");

        cache.finish().expect_err("the state cannot replace a directory");

        assert!(cache.entry_path("one").is_file());
    }

    #[test]
    fn listing_counts_stored_files_of_every_shard_but_not_markers_or_directories() {
        let (_guard, cache) = cache();
        let other = cache.directory.join("other");
        fs::create_dir_all(other.join("nested")).expect("nested directory");
        fs::create_dir_all(&cache.shard).expect("shard");
        write_entry(&other.join("a.json"), Some(at(1_000_000_000)));
        write_entry(&other.join(USED), Some(at(1_500_000_000)));
        // Listed after the marker both by name and by creation order.
        write_entry(&other.join("z.json"), Some(at(1_200_000_000)));
        write_entry(&cache.shard.join(".b.1.0.tmp"), Some(at(2_000_000_000)));
        fs::write(cache.directory.join(STATE), b"{}").expect("state");

        let (mut stored, total) = cache.scan().expect("listed");
        stored.sort_unstable();

        assert_eq!(total, 9);
        assert_eq!(
            stored,
            [
                Stored {
                    shard_used: SystemTime::UNIX_EPOCH,
                    modified: at(2_000_000_000),
                    path: cache.shard.join(".b.1.0.tmp").into_std_path_buf(),
                    size: 3,
                },
                Stored {
                    shard_used: at(1_500_000_000),
                    modified: at(1_000_000_000),
                    path: other.join("a.json").into_std_path_buf(),
                    size: 3,
                },
                Stored {
                    shard_used: at(1_500_000_000),
                    modified: at(1_200_000_000),
                    path: other.join("z.json").into_std_path_buf(),
                    size: 3,
                },
            ]
        );
    }

    #[test]
    fn listing_a_missing_cache_directory_fails() {
        let (_guard, cache) = cache();
        let missing = FindingsCache::in_directory(cache.directory.join("missing"));

        let error = missing.scan().expect_err("the cache directory does not exist");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(windows)]
    fn hold_exclusively(path: &Utf8Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt as _;

        // FILE_FLAG_BACKUP_SEMANTICS lets the handle open a directory as well as a file.
        fs::File::options()
            .read(true)
            .share_mode(0)
            .custom_flags(0x0200_0000)
            .open(path)
            .expect("no other handle holds the fresh test path")
    }

    #[cfg(windows)]
    #[test]
    fn finishing_fails_when_another_shard_cannot_be_listed() {
        let (_guard, cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        let other = cache.directory.join("other");
        fs::create_dir(&other).expect("other shard");
        let _holder = hold_exclusively(&other);

        cache.scan().expect_err("the held shard cannot be listed");
        cache.finish().expect_err("finishing without a state lists the cache");
    }

    #[cfg(unix)]
    #[test]
    fn finishing_fails_when_another_shard_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_guard, cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        let other = cache.directory.join("other");
        fs::create_dir(&other).expect("other shard");
        fs::set_permissions(&other, fs::Permissions::from_mode(0o000)).expect("not listable");
        if fs::read_dir(&other).is_ok() {
            // Running as root, where directory permissions do not apply.
            fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).expect("listable");
            return;
        }

        let scanned = cache.scan();
        let finished = cache.finish();

        // Restore permissions so the temporary directory can be cleaned up.
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).expect("listable");
        scanned.expect_err("the shard without permissions cannot be listed");
        finished.expect_err("finishing without a state lists the cache");
    }

    #[cfg(windows)]
    #[test]
    fn finishing_fails_when_an_entry_over_the_bound_cannot_be_evicted() {
        let (_guard, mut cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        let _holder = hold_exclusively(&cache.entry_path("one"));
        cache.max_bytes = 0;

        cache.finish().expect_err("the held entry cannot be removed");

        assert!(cache.entry_path("one").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn finishing_fails_when_an_entry_over_the_bound_cannot_be_evicted() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_guard, mut cache) = cache();
        cache.put("one", &[finding("wrold")]).expect("cached");
        write_entry(&cache.shard.join(USED), None);
        fs::set_permissions(&cache.shard, fs::Permissions::from_mode(0o555)).expect("read-only shard");
        let probe = cache.shard.join("probe");
        if fs::create_dir(&probe).is_ok() {
            // Running as root, where directory permissions do not apply.
            fs::remove_dir(&probe).expect("the probe was just created");
            fs::set_permissions(&cache.shard, fs::Permissions::from_mode(0o755)).expect("writable shard");
            return;
        }
        cache.max_bytes = 0;

        let finished = cache.finish();

        // Restore permissions so the temporary directory can be cleaned up.
        fs::set_permissions(&cache.shard, fs::Permissions::from_mode(0o755)).expect("writable shard");
        finished.expect_err("an entry of a read-only shard cannot be removed");
        assert!(cache.entry_path("one").is_file());
    }

    fn stored(shard_used: u64, modified: u64, name: &str, size: u64) -> Stored {
        Stored {
            shard_used: at(shard_used),
            modified: at(modified),
            path: PathBuf::from(name),
            size,
        }
    }

    #[test]
    fn eviction_removes_the_least_recently_used_project_and_oldest_entry_first_down_to_the_target() {
        let (_guard, mut cache) = cache();
        cache.max_bytes = 40;
        let entries = vec![
            stored(3, 1, "current-old", 10),
            stored(1, 2, "stale-new", 10),
            stored(2, 1, "middle", 10),
            stored(1, 1, "stale-old", 10),
            stored(3, 2, "current-new", 10),
        ];
        let mut removed = Vec::new();

        let total = cache
            .evict(entries, 50, &mut |path| {
                removed.push(path.to_path_buf());
                Ok(())
            })
            .expect("evicted");

        assert_eq!(removed, [PathBuf::from("stale-old"), PathBuf::from("stale-new")]);
        assert_eq!(total, 30);
        assert_eq!(cache.stats().evictions, 2);
    }

    #[test]
    fn eviction_stops_once_the_total_reaches_the_target_exactly() {
        let (_guard, mut cache) = cache();
        cache.max_bytes = 40;
        let mut removed = 0;

        let total = cache
            .evict(vec![stored(1, 1, "a", 10), stored(1, 2, "b", 10)], 40, &mut |_path| {
                removed += 1;
                Ok(())
            })
            .expect("evicted");

        assert_eq!((total, removed), (30, 1));
    }

    #[test]
    fn eviction_subtracts_entries_a_peer_removed_without_counting_them() {
        let (_guard, mut cache) = cache();
        cache.max_bytes = 4;

        let total = cache
            .evict(vec![stored(1, 1, "gone", 7), stored(1, 2, "kept", 3)], 10, &mut |_path| {
                Err(io::Error::from(io::ErrorKind::NotFound))
            })
            .expect("a peer already removed it");

        assert_eq!(total, 3);
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn eviction_reports_an_entry_that_cannot_be_removed() {
        let (_guard, mut cache) = cache();
        cache.max_bytes = 4;

        let error = cache
            .evict(vec![stored(1, 1, "blocked", 7)], 7, &mut |_path| {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            })
            .expect_err("the removal failure propagates");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn scanning_skips_an_entry_a_peer_removed_after_it_was_listed() {
        let (_guard, cache) = cache();
        cache.put(&format!("{:064x}", 1), &[finding("wrold")]).expect("cached");
        cache.put(&format!("{:064x}", 2), &[finding("wrold")]).expect("cached");
        let (_all, total) = cache.scan().expect("listed");
        let gone = format!("{:064x}.json", 1);

        let (stored, remaining) = cache
            .scan_with(&mut |entry| {
                if entry.file_name() == gone.as_str() {
                    Err(io::Error::from(io::ErrorKind::NotFound))
                } else {
                    entry.metadata()
                }
            })
            .expect("a vanished entry is skipped");

        assert_eq!(stored.len(), 1);
        assert_eq!(remaining, total / 2);
    }

    #[test]
    fn scanning_reports_an_entry_that_cannot_be_inspected() {
        let (_guard, cache) = cache();
        cache.put(&format!("{:064x}", 1), &[finding("wrold")]).expect("cached");

        let error = cache
            .scan_with(&mut |_entry| Err(io::Error::from(io::ErrorKind::PermissionDenied)))
            .expect_err("the metadata failure propagates");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn opening_places_each_project_in_its_own_shard_under_the_schema() {
        let base = Utf8Path::new("cache-home");

        let first = FindingsCache::open(base, Utf8Path::new("first"));
        let second = FindingsCache::open(base, Utf8Path::new("second"));
        let again = FindingsCache::open(base, Utf8Path::new("first"));

        assert_eq!(first.directory, base.join("spellotron").join(SCHEMA));
        assert_eq!(first.shard.parent(), Some(first.directory.as_path()));
        assert_eq!(first.shard.file_name().map(str::len), Some(64));
        assert_ne!(first.shard, second.shard);
        assert_eq!(first.shard, again.shard);
    }
    #[test]
    fn source_path_and_resolved_configuration_all_invalidate_the_key() {
        let (_guard, root) = cache();
        let root = root.directory;
        let (_profile, ordinary) = resolved(Config::default());
        let changed_config = Config {
            min_length: 8,
            ..Config::default()
        };
        let (_profile, changed) = resolved(changed_config);

        let first = key(&root, &ordinary, &root.join("a.rs"), "// the wrold\n", Language::Rust, None).expect("key");
        let changed_source = key(&root, &ordinary, &root.join("a.rs"), "// the word\n", Language::Rust, None).expect("key");
        let changed_path = key(&root, &ordinary, &root.join("b.rs"), "// the wrold\n", Language::Rust, None).expect("key");
        let changed_settings = key(&root, &changed, &root.join("a.rs"), "// the wrold\n", Language::Rust, None).expect("key");

        assert_ne!(first, changed_source);
        assert_ne!(first, changed_path);
        assert_ne!(first, changed_settings);
    }

    #[test]
    fn dictionary_word_list_and_corpus_contents_invalidate_checker_inputs() {
        let (guard, root) = cache();
        let root = root.directory;
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("xx_XX.dic"), "1\nword\n").expect("dictionary");
        fs::write(root.join("words.txt"), "project\n").expect("word list");
        fs::write(root.join("corrections.csv"), "wrold,world\n").expect("corpus");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            word_files: vec![root.join("words.txt")],
            correction_files: vec![root.join("corrections.csv")],
            ..Config::default()
        };

        let initial = checker_fingerprint(&config, &root).expect("fingerprint");
        fs::write(root.join("xx_XX.dic"), "1\nterm\n").expect("dictionary changed");
        let dictionary_changed = checker_fingerprint(&config, &root).expect("fingerprint");
        fs::write(root.join("words.txt"), "another\n").expect("word list changed");
        let words_changed = checker_fingerprint(&config, &root).expect("fingerprint");
        fs::write(root.join("corrections.csv"), "wrold,worth\n").expect("corpus changed");
        let corpus_changed = checker_fingerprint(&config, &root).expect("fingerprint");

        assert_ne!(initial, dictionary_changed);
        assert_ne!(dictionary_changed, words_changed);
        assert_ne!(words_changed, corpus_changed);
        assert_ne!(
            super::resolved_fingerprint(&config, initial),
            super::resolved_fingerprint(&config, dictionary_changed)
        );
        drop(guard);
    }

    #[test]
    fn changed_vocabulary_misses_without_invalidating_the_old_entry() {
        let (guard, cache) = cache();
        let root = cache.directory.clone();
        let path = root.join("terms.txt");
        fs::write(&path, "catalog catalog\n").expect("source");
        let (profile, resolved) = resolved(Config::default());
        let first_vocabulary = Vocabulary::collect(&profile, from_ref(&path), 1, &resolved.config);
        let first_key = key(
            &root,
            &resolved,
            &path,
            "catalog catalog\n",
            Language::PlainText,
            Some(&first_vocabulary),
        )
        .expect("first key");
        cache.put(&first_key, &[finding("wrold")]).expect("cached");

        fs::write(&path, "catalog catalogue\n").expect("changed source");
        let second_vocabulary = Vocabulary::collect(&profile, from_ref(&path), 1, &resolved.config);
        let second_key = key(
            &root,
            &resolved,
            &path,
            "catalog catalog\n",
            Language::PlainText,
            Some(&second_vocabulary),
        )
        .expect("second key");

        assert_ne!(first_key, second_key);
        assert!(matches!(cache.get(&first_key).expect("old lookup"), Lookup::Hit(_)));
        assert!(matches!(cache.get(&second_key).expect("new lookup"), Lookup::Miss));
        drop(guard);
    }

    #[test]
    fn link_target_state_invalidates_findings() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, resolved) = resolved(Config::default());

        let readme = root.join("README.md");
        let target = root.join("guide.md");
        fs::write(&target, "# One\n").expect("target");
        let source = "[guide](guide.md#one)\n";
        let before_target = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("key");
        fs::write(&target, "# Two\n").expect("target changed");
        let after_target = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("key");

        assert_ne!(before_target, after_target);
    }

    #[test]
    fn a_missing_link_target_still_produces_a_stable_key() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, resolved) = resolved(Config::default());

        let readme = root.join("README.md");
        let source = "[missing](missing.md)\n";

        let first = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("a missing target is hashed as absent");
        let second = key(&root, &resolved, &readme, source, Language::Markdown, None).expect("key");

        assert_eq!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_neither_a_file_nor_a_directory_is_hashed_apart_from_a_missing_one() {
        use std::os::unix::net::UnixListener;

        let (_guard, cache) = cache();
        let root = cache.directory;
        let socket_path = root.join("cache.socket");
        let _listener = UnixListener::bind(socket_path.as_std_path()).expect("a unix socket special file");
        let special = state_digest(&socket_path);
        fs::remove_file(&socket_path).expect("the socket file is removable");

        assert_ne!(special, state_digest(&socket_path));
    }

    #[test]
    fn each_path_kind_hashes_apart_from_a_missing_path() {
        let digest = |kind: PathKind| {
            let mut hash = Sha256::new();
            hash_path_kind(&mut hash, Utf8Path::new("dependency"), kind).expect("missing and other kinds read nothing");
            <[u8; 32]>::from(hash.finalize())
        };

        assert_ne!(digest(PathKind::Other), digest(PathKind::Missing));
    }

    #[test]
    fn directory_names_are_hashed_in_sorted_order() {
        let digest = |names: &[&str]| {
            let mut hash = Sha256::new();
            feed_directory_names(&mut hash, names.iter().map(OsString::from).collect());
            <[u8; 32]>::from(hash.finalize())
        };

        assert_eq!(digest(&["b", "a"]), digest(&["a", "b"]));
    }

    #[test]
    fn get_reports_the_underlying_error_when_the_entry_cannot_be_read() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("directory-shaped");
        fs::create_dir(&path).expect("a directory blocks the entry path");

        let error = cache
            .get("directory-shaped")
            .expect_err("a directory cannot be read as a cache entry");

        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn removing_a_corrupt_entry_that_is_already_gone_is_not_an_error() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("absent");

        let removed = FindingsCache::remove_corrupt(&path, b"corrupt").expect("a missing file is not an error to remove");
        assert!(!removed);
    }

    #[test]
    fn removing_a_corrupt_entry_that_cannot_be_unlinked_is_reported() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("directory-shaped");
        fs::create_dir(&path).expect("a directory in place of the entry");

        let error = FindingsCache::remove_corrupt(&path, b"corrupt").expect_err("a directory cannot be unlinked as a file");

        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));
        fs::remove_dir(&path).expect("cleaned up");
    }

    #[test]
    fn corrupt_cleanup_retains_a_concurrently_repaired_entry() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("repaired");
        let corrupt = b"{not json";
        fs::write(&path, corrupt).expect("corrupt entry");
        let repaired = serde_json::to_vec(&[CachedFinding::from(&finding("wrold"))]).expect("serialized repair");

        let removed = FindingsCache::remove_corrupt_with(&path, corrupt, || fs::write(&path, &repaired), || ())
            .expect("stale cleanup yields to the repair");

        assert!(!removed);
        assert_eq!(fs::read(&path).expect("replacement retained"), repaired);
        assert!(matches!(cache.get("repaired").expect("valid replacement"), Lookup::Hit(_)));
    }

    #[test]
    fn a_spelling_entry_missing_its_segment_kind_is_rejected() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("kindless");
        let malformed = serde_json::json!([{
            "finding": {
                "domain": "spelling",
                "finding": Misspelling::new("wrold", Span::new(0, 5), &[])
            }
        }]);
        fs::write(&path, serde_json::to_vec(&malformed).expect("serialized")).expect("malformed entry");

        let lookup = cache.get("kindless").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { .. }));
        assert!(!path.exists());
    }
    fn assert_input_failure(config: &Config, root: &Utf8Path, denied: &Utf8Path) {
        let mut hash_input = |hash: &mut Sha256, path: &Utf8Path| {
            if path == denied {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected read denial"))
            } else {
                hash_file(hash, path)
            }
        };
        let error = checker_fingerprint_with(config, root, &mut hash_input).expect_err("the injected read failure propagates");

        assert!(
            matches!(
                error,
                Error::Io {
                    operation: IoOperation::Read,
                    path,
                    source
                } if path == denied && source.kind() == io::ErrorKind::PermissionDenied
                    && source.to_string().contains("injected read denial")
            ),
            "the exact read error and path must reach the caller"
        );
    }

    #[test]
    fn an_unreadable_affix_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let aff = root.join("xx_XX.aff");
        fs::write(&aff, "SET UTF-8\n").expect("affix");
        fs::write(root.join("xx_XX.dic"), "1\nword\n").expect("dictionary");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &aff);
    }

    #[test]
    fn an_unreadable_dictionary_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix");
        let dic = root.join("xx_XX.dic");
        fs::write(&dic, "1\nword\n").expect("dictionary");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &dic);
    }

    #[test]
    fn an_unknown_domain_vocabulary_is_reported_by_name() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let config = Config {
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };

        let error = checker_fingerprint(&config, &root).expect_err("an unknown vocabulary cannot be fingerprinted");

        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));
    }

    #[test]
    fn observed_checker_fingerprint_preserves_validation_and_input_order() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        fs::write(root.join("xx_XX.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("xx_XX.dic"), "1\nword\n").expect("dictionary");
        fs::write(root.join("words.txt"), "project\n").expect("word list");
        fs::write(root.join("corrections.csv"), "wrold,world\n").expect("corrections");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            domain_vocabularies: vec![builtin::names()[0].to_owned()],
            word_files: vec![root.join("words.txt")],
            correction_files: vec![root.join("corrections.csv")],
            ..Config::default()
        };
        let mut observed = super::CheckerFingerprint::new(&config).expect("observed fingerprint");
        for path in [
            root.join("xx_XX.aff"),
            root.join("xx_XX.dic"),
            root.join("words.txt"),
            root.join("corrections.csv"),
        ] {
            observed.observe(&path, &fs::read(&path).expect("input"));
        }
        assert_eq!(
            observed.finish(),
            checker_fingerprint(&config, &root).expect("independent fingerprint")
        );

        let invalid = Config {
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };
        let error = super::CheckerFingerprint::new(&invalid).expect_err("unknown vocabulary");
        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));
    }

    #[test]
    fn observed_checker_fingerprint_does_not_retain_input_bytes() {
        let config = Config {
            languages: vec![String::from("xx_XX")],
            ..Config::default()
        };
        let mut observed = super::CheckerFingerprint::new(&config).expect("fingerprint");
        let large = vec![b'x'; 16 * 1024 * 1024];

        observed.observe(Utf8Path::new("xx_XX.aff"), &large);
        observed.observe(Utf8Path::new("xx_XX.dic"), &large);

        let _fingerprint = observed.finish();
    }

    #[test]
    fn observed_input_framing_keeps_paths_and_byte_boundaries_distinct() {
        let config = Config {
            languages: vec![String::from("xx_XX")],
            ..Config::default()
        };
        let mut first = super::CheckerFingerprint::new(&config).expect("first fingerprint");
        first.observe(Utf8Path::new("a"), b"bc");
        first.observe(Utf8Path::new("d"), b"e");

        let mut second = super::CheckerFingerprint::new(&config).expect("second fingerprint");
        second.observe(Utf8Path::new("ab"), b"c");
        second.observe(Utf8Path::new("d"), b"e");

        assert_ne!(first.finish(), second.finish());
    }

    #[test]
    fn invalid_dependency_paths_propagate_metadata_errors() {
        let mut hash = Sha256::new();
        let error = hash_path_state(&mut hash, Utf8Path::new("invalid\0path")).expect_err("the path is invalid");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn an_unreadable_word_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let words = root.join("words.txt");
        fs::write(&words, "project\n").expect("word list");
        let config = Config {
            word_files: vec![words.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &words);
    }

    #[test]
    fn an_unreadable_correction_file_is_reported_as_an_io_error() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let corrections = root.join("corrections.csv");
        fs::write(&corrections, "wrold,world\n").expect("corpus");
        let config = Config {
            correction_files: vec![corrections.clone()],
            ..Config::default()
        };

        assert_input_failure(&config, &root, &corrections);
    }

    #[test]
    fn replacement_pairs_syntax_overrides_and_corrections_each_invalidate_the_key() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, ordinary) = resolved(Config::default());
        let (_profile, replaced) = resolved(Config {
            replacements: BTreeMap::from([(String::from("color"), String::from("colour"))]),
            ..Config::default()
        });
        let (_profile, syntaxed) = resolved(Config {
            syntax: BTreeMap::from([(String::from("*.foo"), String::from("rust"))]),
            ..Config::default()
        });
        let (_profile, corrected) = resolved(Config {
            corrections: BTreeMap::from([(String::from("wrold"), vec![String::from("world")])]),
            ..Config::default()
        });

        let source = "// the word\n";
        let base = key(&root, &ordinary, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_replacement = key(&root, &replaced, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_syntax = key(&root, &syntaxed, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_corrections = key(&root, &corrected, &root.join("a.rs"), source, Language::Rust, None).expect("key");

        assert_ne!(base, with_replacement);
        assert_ne!(base, with_syntax);
        assert_ne!(base, with_corrections);
    }

    #[test]
    fn changing_a_view_invalidates_the_key() {
        let view = |path: &str, kind: &str| {
            ViewRule::compile(&RawView {
                paths: vec![String::from("**/*.json")],
                format: Some(String::from("json")),
                select: vec![RawSelect {
                    path: String::from(path),
                    kind: String::from(kind),
                    markdown: false,
                }],
            })
            .expect("a valid view")
        };

        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, ordinary) = resolved(Config::default());
        let (_profile, viewed) = resolved(Config {
            views: vec![view("info.description", "prose")],
            ..Config::default()
        });
        let (_profile, retagged) = resolved(Config {
            views: vec![view("info.description", "string")],
            ..Config::default()
        });
        let (_profile, reselected) = resolved(Config {
            views: vec![view("info.title", "prose")],
            ..Config::default()
        });

        let source = "// the word\n";
        let base = key(&root, &ordinary, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_view = key(&root, &viewed, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_retag = key(&root, &retagged, &root.join("a.rs"), source, Language::Rust, None).expect("key");
        let with_reselect = key(&root, &reselected, &root.join("a.rs"), source, Language::Rust, None).expect("key");

        assert_ne!(base, with_view, "adding a view changes the key");
        assert_ne!(with_view, with_retag, "changing a select's kind changes the key");
        assert_ne!(with_view, with_reselect, "changing a selector changes the key");
    }

    fn file_names(directory: &Utf8Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .expect("the test cache directory exists")
            .map(|entry| {
                entry
                    .expect("the test cache directory is listable")
                    .file_name()
                    .into_string()
                    .expect("test file names are UTF-8")
            })
            .collect();
        names.sort_unstable();
        names
    }

    fn write_entry(path: &Utf8Path, modified: Option<SystemTime>) {
        let mut file = fs::File::create_new(path).expect("the test entry name is unused");
        file.write_all(b"abc").expect("the test entry is writable");
        if let Some(modified) = modified {
            file.set_modified(modified).expect("the test entry's modification time is settable");
        }
    }

    fn state_digest(path: &Utf8Path) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash_path_state(&mut hash, path).expect("the test dependency is hashable");
        hash.finalize().into()
    }

    fn view(patterns: &[&str], format: &str, selects: &[(&str, &str, bool)]) -> ViewRule {
        ViewRule::compile(&RawView {
            paths: patterns.iter().map(|&pattern| pattern.to_owned()).collect(),
            format: Some(format.to_owned()),
            select: selects
                .iter()
                .map(|&(path, kind, markdown)| RawSelect {
                    path: path.to_owned(),
                    kind: kind.to_owned(),
                    markdown,
                })
                .collect(),
        })
        .expect("the test view is valid")
    }

    fn vocabulary(usages: &[(&str, usize, &str, usize)], capacity: usize) -> Vocabulary {
        let mut counts = WordCounts::with_capacity_and_hasher(capacity, FxBuildHasher);
        for &(word, count, path, line) in usages {
            let _previous = counts.insert(
                CompactString::from(word),
                Usage {
                    count,
                    first: Origin {
                        path: Utf8PathBuf::from(path),
                        line,
                    },
                },
            );
        }
        Vocabulary::from_counts(counts)
    }

    #[test]
    fn a_corrupt_entry_a_peer_removes_after_revalidation_is_not_reported_as_removed() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("broken");
        fs::write(&path, b"not json").expect("corrupt entry");

        let removed = FindingsCache::remove_corrupt_with(
            &path,
            b"not json",
            || Ok(()),
            || fs::remove_file(&path).expect("the entry exists until the simulated peer removes it"),
        )
        .expect("an entry that vanished before unlinking is not an error");

        assert!(!removed);
        assert!(!path.exists());
    }

    #[test]
    fn a_corrupt_entry_replaced_by_a_directory_after_revalidation_reports_the_unlink_failure() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("broken");
        fs::write(&path, b"not json").expect("corrupt entry");

        let error = FindingsCache::remove_corrupt_with(
            &path,
            b"not json",
            || Ok(()),
            || {
                fs::remove_file(&path).expect("the entry exists until the simulated peer replaces it");
                fs::create_dir(&path).expect("the vacated entry name is free");
            },
        )
        .expect_err("a directory cannot be unlinked as a file");

        assert!(matches!(
            error.kind(),
            io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
        ));
        assert!(path.is_dir());
    }

    #[test]
    fn an_entry_with_an_unknown_segment_kind_is_healed() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).expect("shard");
        let path = cache.entry_path("unknown-kind");
        let malformed = serde_json::json!([{
            "kind": "no-such-kind",
            "finding": {
                "domain": "spelling",
                "finding": Misspelling::new("wrold", Span::new(0, 5), &[])
            }
        }]);
        fs::write(&path, serde_json::to_vec(&malformed).expect("serialized")).expect("malformed entry");

        let lookup = cache.get("unknown-kind").expect("self-healed");

        assert!(matches!(lookup, Lookup::Healed { message } if message == format!("removed corrupt findings cache entry {path}")));
        assert!(!path.exists());
    }
    #[test]
    fn checker_fingerprints_cover_domain_vocabularies_and_the_builtin_correction_corpus() {
        let names = builtin::names();
        let fingerprint = |config: &Config| CheckerFingerprint::new(config).expect("the vocabularies are built in").finish();
        let first = Config {
            domain_vocabularies: vec![names[0].to_owned()],
            ..Config::default()
        };
        let second = Config {
            domain_vocabularies: vec![names[1].to_owned()],
            ..Config::default()
        };
        let uncorrected = Config {
            use_builtin_english_corrections: false,
            ..Config::default()
        };

        assert_ne!(fingerprint(&first), fingerprint(&second));
        assert_ne!(fingerprint(&Config::default()), fingerprint(&uncorrected));
    }

    #[test]
    fn the_project_root_and_language_each_invalidate_the_key() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, resolved) = resolved(Config::default());
        let path = root.join("a.txt");
        let source = "the word\n";

        let base = key(&root, &resolved, &path, source, Language::PlainText, None).expect("key");
        let other_root = key(&root.join("nested"), &resolved, &path, source, Language::PlainText, None).expect("key");
        let other_language = key(&root, &resolved, &path, source, Language::Rust, None).expect("key");

        assert_ne!(base, other_root);
        assert_ne!(base, other_language);
    }

    #[test]
    fn link_targets_are_dependencies_only_of_link_checked_markdown() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, checked) = resolved(Config::default());
        let (_profile, unchecked) = resolved(Config {
            markdown_links: false,
            ..Config::default()
        });
        let target = root.join("guide.md");
        fs::write(&target, "# One\n").expect("target");
        let source = "[guide](guide.md)\n";
        let keys = || {
            [
                key(&root, &checked, &root.join("notes.rs"), source, Language::Rust, None).expect("key"),
                key(&root, &unchecked, &root.join("README.md"), source, Language::Markdown, None).expect("key"),
            ]
        };

        let before = keys();
        fs::write(&target, "# Two\n").expect("target changed");

        assert_eq!(keys(), before);
    }

    #[test]
    fn an_unresolvable_project_root_is_reported_for_link_checked_markdown() {
        let (_guard, cache) = cache();
        let root = cache.directory.join("invalid\0root");
        let (_profile, resolved) = resolved(Config::default());

        let error = key(
            &root,
            &resolved,
            &root.join("README.md"),
            "[guide](guide.md)\n",
            Language::Markdown,
            None,
        )
        .expect_err("a root containing NUL cannot be resolved");

        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(matches!(
            error.get_ref().and_then(|inner| inner.downcast_ref::<Error>()),
            Some(Error::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidInput
        ));
    }

    #[cfg(windows)]
    #[test]
    fn an_unreadable_link_target_fails_the_key() {
        let (_guard, cache) = cache();
        let root = cache.directory;
        let (_profile, resolved) = resolved(Config::default());
        let target = root.join("guide.md");
        fs::write(&target, "# Guide\n").expect("target");
        let holder = fs::File::options().read(true).write(true).open(&target).expect("target handle");
        holder.lock().expect("no other handle locks the fresh target");

        let error = key(
            &root,
            &resolved,
            &root.join("README.md"),
            "[guide](guide.md)\n",
            Language::Markdown,
            None,
        )
        .expect_err("the locked target cannot be read");

        // ERROR_LOCK_VIOLATION: another handle holds a byte-range lock on the target.
        assert_eq!(error.raw_os_error(), Some(33));
    }

    #[test]
    fn a_file_digest_reports_open_and_read_failures() {
        let (_guard, cache) = cache();

        let error = file_digest(cache.directory.join("missing").as_std_path()).expect_err("the file does not exist");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        #[cfg(windows)]
        {
            let path = cache.directory.join("locked");
            fs::write(&path, "content").expect("file");
            let holder = fs::File::options().read(true).write(true).open(&path).expect("file handle");
            holder.lock().expect("no other handle locks the fresh file");
            let error = file_digest(path.as_std_path()).expect_err("the locked file cannot be read");
            // ERROR_LOCK_VIOLATION: another handle holds a byte-range lock on the file.
            assert_eq!(error.raw_os_error(), Some(33));
        }
        #[cfg(not(windows))]
        {
            let error = file_digest(cache.directory.as_std_path()).expect_err("a directory cannot be read as a file");
            assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
        }
    }

    #[test]
    fn a_link_target_that_cannot_be_inspected_fails_the_key() {
        let key = CacheKey {
            stable: Sha256::new(),
            link_inputs: vec![Utf8PathBuf::from("invalid\0path")],
        };

        let remembered = key.current(Some(&LinkStates::default())).expect_err("the path is invalid");
        let current = key.current(None).expect_err("the path is invalid");

        assert_ne!(remembered.kind(), io::ErrorKind::NotFound);
        assert_eq!(remembered.kind(), current.kind());
    }

    #[test]
    fn hashing_a_missing_file_reports_not_found() {
        let (_guard, cache) = cache();

        let error = hash_file(&mut Sha256::new(), &cache.directory.join("missing")).expect_err("the file does not exist");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_file_read_failure_is_reported() {
        let (_guard, cache) = cache();

        #[cfg(windows)]
        let error = {
            let path = cache.directory.join("locked");
            fs::write(&path, "content").expect("file");
            let holder = fs::File::options().read(true).write(true).open(&path).expect("file handle");
            holder.lock().expect("no other handle locks the fresh file");
            let error = hash_file(&mut Sha256::new(), &path).expect_err("the locked file cannot be read");
            // ERROR_LOCK_VIOLATION: another handle holds a byte-range lock on the file.
            assert_eq!(error.raw_os_error(), Some(33));
            error
        };
        #[cfg(not(windows))]
        let error = {
            let error = hash_file(&mut Sha256::new(), &cache.directory).expect_err("a directory cannot be read as a file");
            assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
            error
        };

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn directory_state_distinguishes_absence_and_each_entry_name() {
        let (_guard, cache) = cache();
        let directory = cache.directory.join("docs");

        let absent = state_digest(&directory);
        fs::create_dir(&directory).expect("directory");
        fs::write(directory.join("missing"), "").expect("an entry named like the absence tag");
        let named_missing = state_digest(&directory);
        fs::rename(directory.join("missing"), directory.join("renamed")).expect("renamed");
        let renamed = state_digest(&directory);
        fs::write(directory.join("added"), "").expect("added entry");
        let added = state_digest(&directory);

        assert_ne!(absent, named_missing);
        assert_ne!(named_missing, renamed);
        assert_ne!(renamed, added);
    }

    #[test]
    fn vocabulary_fingerprints_ignore_map_order_but_cover_every_usage_field() {
        let usages = [
            ("alpha", 1, "a.txt", 1),
            ("bravo", 2, "b.txt", 2),
            ("charlie", 3, "c.txt", 3),
            ("delta", 4, "d.txt", 4),
            ("echo", 5, "e.txt", 5),
            ("foxtrot", 6, "f.txt", 6),
        ];
        let mut reversed = usages;
        reversed.reverse();
        let compact = vocabulary(&usages, 0);
        let sparse = vocabulary(&reversed, 1024);
        let order = |vocabulary: &Vocabulary| vocabulary.usages().keys().cloned().collect::<Vec<_>>();
        assert_ne!(order(&compact), order(&sparse), "the two maps must iterate in different orders");

        assert_eq!(vocabulary_fingerprint(&compact), vocabulary_fingerprint(&sparse));

        let base = vocabulary_fingerprint(&vocabulary(&[("catalog", 2, "a.txt", 1)], 0));
        for changed in [
            ("catalogue", 2, "a.txt", 1),
            ("catalog", 3, "a.txt", 1),
            ("catalog", 2, "b.txt", 1),
            ("catalog", 2, "a.txt", 2),
        ] {
            assert_ne!(base, vocabulary_fingerprint(&vocabulary(&[changed], 0)), "{changed:?}");
        }
    }

    #[test]
    fn every_resolved_setting_and_its_framing_reach_the_fingerprint() {
        let strings = |values: &[&str]| values.iter().map(|&value| value.to_owned()).collect::<Vec<_>>();
        let paths = |values: &[&str]| values.iter().map(|&value| Utf8PathBuf::from(value)).collect::<Vec<_>>();
        let pairs = |values: &[(&str, &str)]| {
            values
                .iter()
                .map(|&(key, value)| (key.to_owned(), value.to_owned()))
                .collect::<BTreeMap<_, _>>()
        };
        let corrections = |values: &[(&str, &[&str])]| {
            values
                .iter()
                .map(|&(word, replacements)| (word.to_owned(), strings(replacements)))
                .collect::<BTreeMap<_, _>>()
        };
        let with = |change: &dyn Fn(&mut Config)| {
            let mut config = Config::default();
            change(&mut config);
            config
        };
        let json = |selects: &[(&str, &str, bool)]| view(&["**/*.json"], "json", selects);

        let cases: Vec<(&str, Config, Config)> = vec![
            (
                "languages",
                with(&|config| config.languages = strings(&["en_US"])),
                with(&|config| config.languages = strings(&["en_GB"])),
            ),
            (
                "search paths",
                with(&|config| config.search_paths = paths(&["a"])),
                with(&|config| config.search_paths = paths(&["b"])),
            ),
            (
                "replacement files",
                Config::default(),
                with(&|config| config.replacement_files = paths(&["x"])),
            ),
            (
                "segments",
                with(&|config| config.segments = vec![SegmentKind::Comment]),
                with(&|config| config.segments = vec![SegmentKind::StringLiteral]),
            ),
            ("min length", Config::default(), with(&|config| config.min_length += 1)),
            (
                "builtin dictionary",
                Config::default(),
                with(&|config| config.use_builtin_english_dictionary = !config.use_builtin_english_dictionary),
            ),
            (
                "system dictionaries",
                Config::default(),
                with(&|config| config.use_system_dictionaries = !config.use_system_dictionaries),
            ),
            (
                "word files",
                Config::default(),
                with(&|config| config.word_files = paths(&["words.txt"])),
            ),
            (
                "word file names",
                with(&|config| config.word_files = paths(&["a"])),
                with(&|config| config.word_files = paths(&["b"])),
            ),
            (
                "domain vocabularies",
                Config::default(),
                with(&|config| config.domain_vocabularies = strings(&["x"])),
            ),
            ("words", Config::default(), with(&|config| config.words = strings(&["x"]))),
            (
                "string list counts",
                with(&|config| config.domain_vocabularies = strings(&["x"])),
                with(&|config| config.words = strings(&["x"])),
            ),
            (
                "correction map counts",
                with(&|config| config.corrections = corrections(&[("w", &[])])),
                with(&|config| config.replacements = pairs(&[("w", "\0\0\0\0\0\0\0\0")])),
            ),
            // Without the correction count, an empty correction list for a word of eight NUL bytes and a
            // replacement of that word by itself feed byte-identical frames.
            (
                "correction map framing",
                with(&|config| config.corrections = corrections(&[("\0\0\0\0\0\0\0\0", &[])])),
                with(&|config| config.replacements = pairs(&[("\0\0\0\0\0\0\0\0", "\0\0\0\0\0\0\0\0")])),
            ),
            (
                "corrected words",
                with(&|config| config.corrections = corrections(&[("a", &["x"])])),
                with(&|config| config.corrections = corrections(&[("b", &["x"])])),
            ),
            (
                "correction lists",
                with(&|config| config.corrections = corrections(&[("a", &["x"])])),
                with(&|config| config.corrections = corrections(&[("a", &["y"])])),
            ),
            (
                "replaced words",
                with(&|config| config.replacements = pairs(&[("a", "c")])),
                with(&|config| config.replacements = pairs(&[("b", "c")])),
            ),
            (
                "replacements",
                with(&|config| config.replacements = pairs(&[("a", "b")])),
                with(&|config| config.replacements = pairs(&[("a", "c")])),
            ),
            (
                "value framing",
                with(&|config| config.replacements = pairs(&[("ab", "c")])),
                with(&|config| config.replacements = pairs(&[("a", "bc")])),
            ),
            (
                "forbidden files",
                Config::default(),
                with(&|config| config.forbidden_files = paths(&["x"])),
            ),
            (
                "path list counts",
                with(&|config| config.forbidden_files = paths(&["x"])),
                with(&|config| config.forbidden = BTreeSet::from(["x".to_owned()])),
            ),
            (
                "forbidden words",
                Config::default(),
                with(&|config| config.forbidden = BTreeSet::from(["x".to_owned()])),
            ),
            (
                "builtin corrections",
                Config::default(),
                with(&|config| config.use_builtin_english_corrections = !config.use_builtin_english_corrections),
            ),
            (
                "correction files",
                Config::default(),
                with(&|config| config.correction_files = paths(&["x"])),
            ),
            (
                "include",
                with(&|config| config.include = strings(&["a"])),
                with(&|config| config.include = strings(&["b"])),
            ),
            (
                "exclude",
                with(&|config| config.exclude = strings(&["a"])),
                with(&|config| config.exclude = strings(&["b"])),
            ),
            (
                "gitignore",
                Config::default(),
                with(&|config| config.respect_gitignore = !config.respect_gitignore),
            ),
            (
                "hidden files",
                Config::default(),
                with(&|config| config.visit_hidden = !config.visit_hidden),
            ),
            (
                "syntax patterns",
                with(&|config| config.syntax = pairs(&[("a", "rust")])),
                with(&|config| config.syntax = pairs(&[("b", "rust")])),
            ),
            (
                "syntax languages",
                with(&|config| config.syntax = pairs(&[("a", "rust")])),
                with(&|config| config.syntax = pairs(&[("a", "toml")])),
            ),
            (
                "acronyms",
                Config::default(),
                with(&|config| config.skip_acronyms = !config.skip_acronyms),
            ),
            (
                "words with digits",
                Config::default(),
                with(&|config| config.skip_words_with_digits = !config.skip_words_with_digits),
            ),
            (
                "identifier splitting",
                Config::default(),
                with(&|config| config.split_identifiers = !config.split_identifiers),
            ),
            ("suggestion limit", Config::default(), with(&|config| config.max_suggestions += 1)),
            (
                "skip patterns",
                with(&|config| config.skip_patterns = strings(&["a"])),
                with(&|config| config.skip_patterns = strings(&["b"])),
            ),
            (
                "markdown links",
                Config::default(),
                with(&|config| config.markdown_links = !config.markdown_links),
            ),
            (
                "english variants",
                Config::default(),
                with(&|config| config.report_english_variants = !config.report_english_variants),
            ),
            (
                "sic suppression",
                Config::default(),
                with(&|config| config.sic_suppression = !config.sic_suppression),
            ),
            (
                "view patterns",
                with(&|config| config.views = vec![view(&["*.json"], "json", &[])]),
                with(&|config| config.views = vec![view(&["*.yaml"], "json", &[])]),
            ),
            (
                "view formats",
                with(&|config| config.views = vec![view(&["*.json"], "json", &[])]),
                with(&|config| config.views = vec![view(&["*.json"], "yaml", &[])]),
            ),
            (
                "markdown selects",
                with(&|config| config.views = vec![json(&[("info", "prose", false)])]),
                with(&|config| config.views = vec![json(&[("info", "prose", true)])]),
            ),
            (
                "select paths",
                with(&|config| config.views = vec![json(&[("info", "prose", false)])]),
                with(&|config| config.views = vec![json(&[("title", "prose", false)])]),
            ),
            (
                "select kinds",
                with(&|config| config.views = vec![json(&[("info", "prose", false)])]),
                with(&|config| config.views = vec![json(&[("info", "identifier", false)])]),
            ),
            // Without the select count, the second select of the first view and the count-framed
            // patterns of the following view feed byte-identical frames.
            (
                "select counts",
                with(&|config| {
                    config.views = vec![
                        json(&[("info", "prose", false), ("\u{4}\0\0\0\0\0\0\0", "prose", true)]),
                        view(&["x"], "json", &[]),
                    ];
                }),
                with(&|config| {
                    config.views = vec![
                        json(&[("info", "prose", false)]),
                        view(&["prose", "\u{1}", "\u{1}\0\0\0\0\0\0\0", "x"], "json", &[]),
                    ];
                }),
            ),
        ];

        for (name, left, right) in cases {
            assert_ne!(left, right, "{name}: the configurations differ");
            assert_ne!(
                resolved_fingerprint(&left, [0; 32]),
                resolved_fingerprint(&right, [0; 32]),
                "{name}"
            );
        }
    }

    #[test]
    fn an_entry_within_max_entry_bytes_is_written() {
        let (_guard, cache) = cache();
        let findings = vec![finding("wrold")];
        cache.put("small", &findings).expect("written");
        assert_eq!(cache.stats().writes, 1);
        assert_hit(&cache.get("small").expect("read"));
    }

    #[test]
    fn an_entry_one_byte_over_max_entry_bytes_is_silently_dropped() {
        let (_guard, cache) = cache();
        let sample = finding(&"x".repeat(super::MAX_ENTRY_BYTES));
        let overhead = serde_json::to_vec(&[CachedFinding::from(&sample)])
            .expect("a finding serializes")
            .len()
            - super::MAX_ENTRY_BYTES;
        let findings = [finding(&"x".repeat(super::MAX_ENTRY_BYTES - overhead + 1))];

        cache
            .put("oversized", &findings)
            .expect("oversized entries are dropped rather than rejected");

        assert!(!cache.entry_path("oversized").exists());
        assert_eq!(cache.stats().writes, 0, "oversized entry must not be written");
        assert!(
            matches!(cache.get("oversized").expect("read"), Lookup::Miss),
            "oversized entry must not be readable"
        );
    }
}

#[cfg(test)]
mod service_regressions {
    use cargo_spellotron_engine::Span;

    use super::*;

    fn cache() -> (tempfile::TempDir, FindingsCache) {
        let guard = tempfile::TempDir::new().expect("a temporary directory is available to tests");
        let directory = Utf8PathBuf::from_path_buf(guard.path().to_owned()).expect("the test temporary directory has a UTF-8 path");
        (guard, FindingsCache::in_directory(directory))
    }

    #[test]
    fn rewriting_an_entry_is_counted_once_by_a_listing() {
        let (_guard, cache) = cache();
        cache.put("one", &[]).unwrap();
        cache.put("one", &[]).unwrap();

        cache.finish().unwrap();

        let bytes = fs::metadata(cache.entry_path("one")).unwrap().len();
        assert_eq!(cache.read_state(), Some(CacheState { bytes, runs: 0 }));
    }

    #[test]
    fn a_failed_revalidation_keeps_the_corrupt_entry() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).unwrap();
        let path = cache.entry_path("broken");
        fs::write(&path, b"not json").unwrap();

        let error =
            FindingsCache::remove_corrupt_with(&path, b"not json", || Err(io::Error::other("injected revalidation failure")), || ())
                .unwrap_err();

        assert_eq!(error.to_string(), "injected revalidation failure");
        assert!(path.is_file());
    }

    #[test]
    fn dictionary_search_paths_are_part_of_the_resolved_fingerprint() {
        let elsewhere = Config {
            search_paths: vec![Utf8PathBuf::from("elsewhere")],
            ..Config::default()
        };

        assert_ne!(
            resolved_fingerprint(&Config::default(), [0; 32]),
            resolved_fingerprint(&elsewhere, [0; 32])
        );
    }

    #[test]
    fn concurrently_repaired_entries_are_retained_and_reported() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).unwrap();
        fs::write(cache.entry_path("requested"), b"not json").unwrap();

        let lookup = cache
            .get_with_cleanup("requested", |cache, path, expected| {
                cache.put("requested", &[])?;
                FindingsCache::remove_corrupt(path, expected)
            })
            .unwrap();

        assert!(
            matches!(lookup, Lookup::Healed { message } if message == format!("left concurrently replaced findings cache entry {} intact", cache.entry_path("requested")))
        );
        assert!(matches!(cache.get("requested").unwrap(), Lookup::Hit(findings) if findings.is_empty()));
    }

    #[test]
    fn cleanup_failures_propagate_instead_of_becoming_misses() {
        let (_guard, cache) = cache();
        fs::create_dir_all(&cache.shard).unwrap();
        fs::write(cache.entry_path("requested"), b"not json").unwrap();

        let error = cache
            .get_with_cleanup("requested", |_cache, _path, _expected| {
                Err(io::Error::other("injected cleanup failure"))
            })
            .unwrap_err();

        assert_eq!(error.to_string(), "injected cleanup failure");
        assert_eq!(cache.stats().misses, 0);
        assert_eq!(cache.stats().corruptions, 0);
    }

    #[test]
    fn an_entry_exactly_at_the_byte_limit_is_published() {
        let (_guard, cache) = cache();
        let finding = |word: &str| Finding::spelling(SegmentKind::Comment, Misspelling::new(word, Span::new(0, word.len()), &[]));
        let sample = finding(&"x".repeat(MAX_ENTRY_BYTES));
        let overhead = serde_json::to_vec(&[CachedFinding::from(&sample)]).unwrap().len() - MAX_ENTRY_BYTES;
        cache.put("boundary", &[finding(&"x".repeat(MAX_ENTRY_BYTES - overhead))]).unwrap();
        assert_eq!(fs::metadata(cache.entry_path("boundary")).unwrap().len(), MAX_ENTRY_BYTES as u64);
        assert_eq!(cache.stats().writes, 1);
    }

    #[test]
    fn language_and_dependency_path_changes_invalidate_fingerprints() {
        let original = Config::default();
        let mut changed = original.clone();
        changed.languages = vec![String::from("en_GB")];
        assert_ne!(resolved_fingerprint(&original, [0; 32]), resolved_fingerprint(&changed, [0; 32]));
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services");
        let digest = |path: &Utf8Path| {
            let mut hash = Sha256::new();
            hash_path_state(&mut hash, path).unwrap();
            <[u8; 32]>::from(hash.finalize())
        };
        assert_ne!(digest(&root.join("missing-one")), digest(&root.join("missing-two")));
    }

    #[cfg(windows)]
    #[test]
    fn eviction_removes_entries_with_non_unicode_names() {
        use std::os::windows::ffi::OsStringExt as _;

        let (_guard, mut cache) = cache();
        fs::create_dir_all(&cache.shard).unwrap();
        let name = std::ffi::OsString::from_wide(&[u16::from(b'x'), 0xd800]);
        let path = cache.shard.as_std_path().join(name);
        let mut stale = File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut stale, b"stale").unwrap();
        stale.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        drop(stale);
        cache.put("current", &[]).unwrap();
        cache.max_bytes = 4;

        cache.finish().unwrap();

        assert!(!path.exists());
        assert!(cache.entry_path("current").exists());
        assert_eq!(cache.read_state(), Some(CacheState { bytes: 2, runs: 0 }));
    }
}
