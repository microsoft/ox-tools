// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Resolves each file to its effective checking configuration.
//!
//! Resolution is cached behind a read-mostly lock so the common path only needs a shared read lock.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::panic::resume_unwind;
use std::sync::{Arc, OnceLock, PoisonError, mpsc};
#[cfg(not(all(loom, feature = "loom")))]
use std::sync::{Condvar, Mutex, MutexGuard, RwLock};
use std::thread;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Language, WordChecker};
#[cfg(all(loom, feature = "loom"))]
use loom::sync::{Condvar, Mutex, MutexGuard, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::config::{Config, Explanation, Layers, OverrideKey, ResolutionPlan};
use crate::project_root::ProjectRoot;
use crate::{Error, discover, engine, findings_cache, patterns};

/// The settings and the checker that apply to one file.
///
/// Resolves per-file overrides and returns shared settings/checkers for concurrent use.
/// Each result is shared, so the cache can grow while threads hold results without copying them.
pub trait Profile: Sync {
    /// The settings and checker to use for `path`.
    ///
    /// # Errors
    ///
    /// Fails if the settings for this path cannot be resolved, or if the checker they describe
    /// cannot be built — a dictionary that is not there, or a word list that is not readable.
    fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error>;

    /// The workspace whose application checks may use the persistent findings cache.
    fn cache_root(&self) -> Option<&Utf8Path>;
}

/// What applies to one file.
#[derive(Debug)]
pub struct Resolved {
    /// The settings in force.
    pub config: Arc<Config>,

    checker: OnceLock<Result<WordChecker, Arc<Error>>>,
    inputs: Mutex<Option<engine::Inputs>>,
    ignores: CompiledIgnores,
    syntax: Arc<discover::Overrides>,
    cache_fingerprint: [u8; 32],
    root: Option<ProjectRoot>,

    /// The directory the configuration's globs are written against, when there is one.
    base: Option<Utf8PathBuf>,
}

#[derive(Debug, Clone)]
enum CompiledIgnores {
    Ready(Arc<patterns::Ignores>),
    Invalid(Arc<str>),
}

impl Resolved {
    fn new(config: Arc<Config>, checker: WordChecker, input_fingerprint: [u8; 32], root: Option<ProjectRoot>) -> Self {
        Self::with_checker(config, OnceLock::from(Ok(checker)), None, input_fingerprint, root)
    }

    /// Settings whose checker is built from `inputs` when it is first asked for.
    fn pending(config: Arc<Config>, inputs: engine::Inputs, input_fingerprint: [u8; 32], root: Option<ProjectRoot>) -> Self {
        Self::with_checker(config, OnceLock::new(), Some(inputs), input_fingerprint, root)
    }

    fn with_checker(
        config: Arc<Config>,
        checker: OnceLock<Result<WordChecker, Arc<Error>>>,
        inputs: Option<engine::Inputs>,
        input_fingerprint: [u8; 32],
        root: Option<ProjectRoot>,
    ) -> Self {
        let ignores = match patterns::Ignores::compile(&config.skip_patterns) {
            Ok(ignores) => CompiledIgnores::Ready(Arc::new(ignores)),
            Err(error) => CompiledIgnores::Invalid(Arc::from(error.to_string())),
        };
        let syntax = Arc::new(discover::Overrides::new(&config.syntax));
        let cache_fingerprint = findings_cache::resolved_fingerprint(&config, input_fingerprint);

        Self {
            config,
            checker,
            inputs: Mutex::new(inputs),
            ignores,
            syntax,
            cache_fingerprint,
            root,
            base: None,
        }
    }

    /// The checker these settings describe, built the first time any caller asks for it.
    ///
    /// A file answered entirely from the findings cache never asks, so a run whose every file is
    /// unchanged never parses a dictionary.
    ///
    /// # Errors
    ///
    /// Fails if a dictionary, word list, or correction file these settings name cannot be parsed,
    /// or an inline word or correction is malformed. The failure is remembered and returned to
    /// every later caller.
    pub fn checker(&self) -> Result<&WordChecker, Error> {
        self.checker
            .get_or_init(|| {
                let inputs = self
                    .inputs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .expect("inputs are taken only by an initializer that runs once, and a panicking build is not caught");
                engine::build_from(&self.config, inputs).map_err(Arc::new)
            })
            .as_ref()
            .map_err(|error| Error::Shared(Arc::clone(error)))
    }

    #[cfg(test)]
    pub(crate) fn is_built(&self) -> bool {
        self.checker.get().is_some()
    }

    /// The skip patterns compiled with these settings.
    pub(crate) fn ignores(&self) -> Result<&patterns::Ignores, Error> {
        match &self.ignores {
            CompiledIgnores::Ready(ignores) => Ok(ignores),
            CompiledIgnores::Invalid(message) => Err(Error::Setting {
                key: String::from("options.skip-patterns"),
                detail: message.to_string(),
            }),
        }
    }

    /// The source language selected by these settings, without consulting a global cache.
    #[must_use]
    pub(crate) fn language_for(&self, path: &Utf8Path) -> Option<Language> {
        self.syntax
            .of(self.relative(path))
            .or_else(|| Language::from_path(path.as_std_path()))
    }

    /// `path` as the configuration's globs see it: relative to the project root they are written
    /// against, as `[[overrides]]` paths are matched.
    #[must_use]
    pub(crate) fn relative<'a>(&self, path: &'a Utf8Path) -> &'a Utf8Path {
        self.base.as_deref().map_or(path, |base| relative_path(base, path))
    }

    #[must_use]
    pub(crate) const fn cache_fingerprint(&self) -> [u8; 32] {
        self.cache_fingerprint
    }

    pub(crate) const fn project_root(&self) -> Option<&ProjectRoot> {
        self.root.as_ref()
    }
}

/// One configuration for every file, for callers that have already resolved it.
#[derive(Debug)]
pub struct Fixed {
    resolved: Arc<Resolved>,
}

impl Fixed {
    /// Creates a profile that answers with the same settings whatever it is asked about.
    #[must_use]
    pub fn new(config: Config, checker: WordChecker) -> Self {
        let config = Arc::new(config);

        Self {
            resolved: Arc::new(Resolved::new(
                config, checker,
                // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "A fixed profile reports no cache root, so its fingerprint never keys the findings cache; any constant is equally stable.")]
                [0; 32], None,
            )),
        }
    }
}

impl Profile for Fixed {
    fn for_path(&self, _path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
        Ok(Arc::clone(&self.resolved))
    }

    fn cache_root(&self) -> Option<&Utf8Path> {
        None
    }
}

/// Settings resolved per file from a stack of configuration layers.
///
/// Checkers are cached by override key, not by path, so distinct configurations are built once.
#[derive(Debug)]
pub(crate) struct Layered {
    plan: ResolutionPlan,
    root: Utf8PathBuf,
    confined_root: ProjectRoot,

    /// Configurations interned by override key.
    settings: Mutex<FxHashMap<OverrideKey, Arc<Config>>>,

    /// Checkers interned by override key. Read-mostly: the common path only needs a shared lock.
    built: RwLock<FxHashMap<OverrideKey, BuiltEntry>>,

    /// Whether checkers are built with their settings rather than on first use.
    eager: bool,
}

#[derive(Debug)]
enum BuiltEntry {
    Ready(Arc<Resolved>),
    InFlight(Arc<BuildFlight>),
    Failed(Arc<Error>),
}

#[derive(Debug)]
struct BuildFlight {
    state: Mutex<BuildState>,
    changed: Condvar,

    #[cfg(any(test, coverage_nightly))]
    waiters: AtomicUsize,
}

#[derive(Debug)]
enum BuildState {
    Running,
    Ready(Arc<Resolved>),
    Retry,
}

enum BuildAction {
    Ready(Arc<Resolved>),
    Failed(Arc<Error>),
    Wait(Arc<BuildFlight>),
    Build(Arc<BuildFlight>),
}

struct PendingBuild<'a> {
    profile: &'a Layered,
    key: &'a OverrideKey,
    flight: Arc<BuildFlight>,
    published: bool,
}

pub(crate) struct ResolutionFailure {
    pub(crate) config: Option<Arc<Config>>,
    pub(crate) error: Error,
}

impl Layered {
    /// Creates a profile that resolves `layers` against each path it is asked about.
    pub(crate) fn new(layers: &Layers, root: Utf8PathBuf) -> Result<Self, Error> {
        let confined_root = ProjectRoot::new(&root)?;
        Ok(Self {
            plan: ResolutionPlan::new(layers, confined_root.clone())?,
            root,
            confined_root,
            settings: Mutex::new(FxHashMap::default()),
            built: RwLock::new(FxHashMap::default()),
            eager: false,
        })
    }

    /// This profile, building each checker as soon as its settings resolve rather than on first
    /// use, so that a checker that cannot be built fails resolution itself.
    pub(crate) const fn with_eager_checkers(mut self) -> Self {
        self.eager = true;
        self
    }

    /// The settings that apply generally, with no file in mind.
    ///
    /// This is what file discovery is driven by, since which files to look at cannot itself depend
    /// on which file is being looked at.
    ///
    /// # Errors
    ///
    /// Fails if the layers disagree in a way that cannot be resolved.
    pub(crate) fn base(&self) -> Result<Config, Error> {
        Ok((*self.config_for_key(&Vec::new())?).clone())
    }

    /// Resolves the general settings and reads every input their checker needs, before any file
    /// is read.
    ///
    /// A missing dictionary or a malformed setting is a reason the tool cannot run, not a fault in a
    /// particular file, and a user should be told so immediately rather than once per file.
    /// Priming also means the common case — a project with no overrides, or none that match — has
    /// its inputs read, validated and fingerprinted once, up front. Parsing the dictionaries into a
    /// checker waits until a file actually needs one, unless a model entry must be validated against
    /// them.
    ///
    /// # Errors
    ///
    /// Fails if the dictionary cannot be found or read, a configured word list or correction file
    /// cannot be read, or a configured word or correction is malformed.
    pub(crate) fn prime(&self) -> Result<(), Error> {
        let _ignored = self.for_path(&self.root.clone())?;

        Ok(())
    }

    /// [`Layered::prime`] on another thread while `discover` runs on this one.
    ///
    /// Discovery needs only the general settings, not a checker, so the two overlap. A priming
    /// failure is still returned ahead of whatever discovery returns, because it is a reason the
    /// tool cannot run at all.
    ///
    /// # Errors
    ///
    /// Fails if priming fails, and otherwise if `discover` does.
    pub(crate) fn prime_during<T>(&self, discover: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
        thread::scope(|scope| {
            let primed = scope.spawn(|| self.prime());
            let discovered = discover();
            primed.join().unwrap_or_else(|panic| resume_unwind(panic))?;
            discovered
        })
    }

    pub(crate) fn prime_paths(&self, paths: &[Utf8PathBuf]) -> Result<(), Error> {
        let mut seen = FxHashSet::default();
        let mut keys = Vec::new();
        for path in paths {
            let key = self.key_for(path)?;
            // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "A repeated key is resolved again through the build cache, which returns the entry already built or in flight; only redundant work changes.")]
            if seen.insert(key.clone()) {
                keys.push(key);
            }
        }

        // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "Every key is still resolved by whichever workers run, so one worker more or fewer changes only concurrency on a host reporting several CPUs; the one-CPU case, where one fewer leaves no worker, cannot be reached because available_parallelism cannot be set in-process.")]
        self.prime_keys_with(&keys, priming_workers(thread::available_parallelism()), |key| self.resolve_key(key))
    }

    /// Resolves every one of `keys`, on up to `threads` workers at once.
    #[expect(clippy::unused_self, reason = "keeps the injectable priming worker tied to its profile")]
    fn prime_keys_with(
        &self,
        keys: &[OverrideKey],
        threads: usize,
        resolve: impl Fn(&OverrideKey) -> Result<Arc<Resolved>, Error> + Send + Sync,
    ) -> Result<(), Error> {
        if
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "For zero keys both paths do no work; for one key the worker and inline paths resolve it exactly once and return the same success/error. A difference exists only for a checker programming panic (worker path converts it, inline path unwinds).")]
        keys.len() <
        // #[gamma::skip(literal.int_decrement, literal.int_to_zero, tag = "performance-only", reason = "For zero keys both paths do no work; for one key the worker and inline paths resolve it exactly once and return the same success/error. A difference exists only for a checker programming panic (worker path converts it, inline path unwinds).")]
        2
        {
            let mut keys = keys.to_vec();
            if let Some(key) = keys.pop() {
                let _resolved = resolve(&key)?;
            }
            return Ok(());
        }

        let workers =
        // #[gamma::skip(iter.min_to_max, tag = "performance-only", reason = "The parallel branch has at least two keys, so min(threads, len-1), min(threads, len+1), and max(threads, len) still create at least one worker. Atomic key allocation and indexed error selection preserve results; only redundant worker count/resource overhead changes.")]
        threads.min(
        // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "The parallel branch has at least two keys, so min(threads, len-1), min(threads, len+1), and max(threads, len) still create at least one worker. Atomic key allocation and indexed error selection preserve results; only redundant worker count/resource overhead changes.")]
        keys.len());
        let next = AtomicUsize::new(0);
        let (results, received) = mpsc::channel();

        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        thread::scope(|scope| {
            for _worker in
                // #[gamma::skip(range.exclusive_to_inclusive, tag = "performance-only", reason = "One extra worker finds the shared key index exhausted and exits; only thread overhead changes.")]
                0..workers
            {
                let results = results.clone();
                let keys = &keys;
                let next = &next;
                let resolve = &resolve;
                let _worker = scope.spawn(move || {
                    loop {
                        // #[gamma::skip(literal.int_decrement, tag = "outofmem", reason = "Never advancing the shared index makes every worker resolve and send key zero forever, growing the result channel until memory is exhausted.")]
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(key) = keys.get(index) else {
                            // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing after the keys are exhausted spins every worker forever, so the scoped threads never join.")]
                            break;
                        };
                        let _ignored = results.send((index, resolve(key)));
                    }
                });
            }
            drop(results);
        });

        let mut first_error = None;
        for (index, result) in received {
            // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "Each key index is sent at most once, so a later error never has an index equal to the recorded one.")]
            if let Err(error) = result
                && first_error.as_ref().is_none_or(|(first, _error)| index < *first)
            {
                first_error = Some((index, error));
            }
        }

        first_error.map_or(Ok(()), |(_index, error)| Err(error))
    }

    /// The settings that apply to `path`, without building a checker for them.
    ///
    /// # Errors
    ///
    /// Fails if the layers disagree in a way that cannot be resolved.
    #[cfg(test)]
    pub(crate) fn settings_for(&self, path: &Utf8Path) -> Result<Arc<Config>, Error> {
        let key = self.key_for(path)?;
        self.config_for_key(&key)
    }

    fn key_for(&self, path: &Utf8Path) -> Result<OverrideKey, Error> {
        self.plan.matching(relative_path(&self.root, path))
    }

    /// The provenance of every setting that applies to `path`.
    pub(crate) fn explanations_for(&self, path: &Utf8Path) -> Result<Vec<Explanation>, Error> {
        self.plan.explain(&self.key_for(path)?)
    }

    fn config_for_key(&self, key: &OverrideKey) -> Result<Arc<Config>, Error> {
        let mut settings = self.settings.lock().map_err(|_poisoned| Error::Setting {
            key: String::from("overrides"),
            detail: String::from("a thread failed while resolving the settings for a file"),
        })?;

        if let Some(config) = settings.get(key) {
            return Ok(Arc::clone(config));
        }

        let config = Arc::new(self.plan.resolve(key)?);
        let _previous = settings.insert(key.clone(), Arc::clone(&config));
        drop(settings);

        Ok(config)
    }

    pub(crate) fn resolve_for_path(&self, path: &Utf8Path, unusable: &[Config]) -> Result<Option<Arc<Resolved>>, ResolutionFailure> {
        let unresolved = |error| ResolutionFailure { config: None, error };
        let key = self.key_for(path).map_err(unresolved)?;
        let config = self.config_for_key(&key).map_err(unresolved)?;
        if unusable.iter().any(|failed| failed == config.as_ref()) {
            return Ok(None);
        }

        self.resolve_key_with(&key, || self.build(Arc::clone(&config)).map(Some))
            .map_err(|error| ResolutionFailure {
                config: Some(config),
                error,
            })
    }

    fn build(&self, config: Arc<Config>) -> Result<Resolved, Error> {
        let mut fingerprint = findings_cache::CheckerFingerprint::new(&config)?;
        let inputs = engine::read_inputs(&config, &self.root, &mut |path, bytes| fingerprint.observe(path, bytes))?;
        let input_fingerprint = fingerprint.finish();
        let root = Some(self.confined_root.clone());

        let mut resolved = if self.eager || inputs.has_model_entries() {
            let checker = engine::build_from(&config, inputs)?;
            Resolved::new(config, checker, input_fingerprint, root)
        } else {
            Resolved::pending(config, inputs, input_fingerprint, root)
        };
        resolved.base = Some(self.root.clone());

        Ok(resolved)
    }

    fn resolve_key(&self, key: &OverrideKey) -> Result<Arc<Resolved>, Error> {
        self.resolve_key_with(key, || {
            let config = self.config_for_key(key)?;
            self.build(config).map(Some)
        })
        .map(|resolved| resolved.expect("the build above never declines a key, so resolution yields Some on success"))
    }

    fn resolve_key_with(
        &self,
        key: &OverrideKey,
        build: impl FnOnce() -> Result<Option<Resolved>, Error>,
    ) -> Result<Option<Arc<Resolved>>, Error> {
        let mut build = Some(build);

        loop {
            match self.build_action(key) {
                BuildAction::Ready(resolved) => return Ok(Some(resolved)),
                BuildAction::Failed(error) => return Err(Error::Shared(error)),
                BuildAction::Wait(flight) => {
                    if let Some(resolved) = flight.wait() {
                        return Ok(Some(resolved));
                    }
                }
                BuildAction::Build(flight) => {
                    let mut pending = PendingBuild::new(self, key, Arc::clone(&flight));
                    let resolved = match build.take().expect("a caller can build a key only once")() {
                        Ok(Some(resolved)) => Arc::new(resolved),
                        Ok(None) => return Ok(None),
                        Err(error) => {
                            let error = Arc::new(error);
                            // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Without recording the failure, the key's entry stays in flight and its waiters are never woken, so every later build of the key blocks forever.")]
                            self.fail(key, &flight, Arc::clone(&error));
                            // #[gamma::skip(stmt.delete_assign, literal.bool_flip, tag = "equivalent", reason = "fail has already replaced this flight's entry with Failed and signalled Retry, so the abandon an unpublished guard runs finds no in-flight entry to remove and only repeats the Retry signal.")]
                            pending.published = true;
                            return Err(Error::Shared(error));
                        }
                    };

                    // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
                    self.publish(key, &flight, Arc::clone(&resolved));
                    // #[gamma::skip(stmt.delete_assign, literal.bool_flip, tag = "equivalent", reason = "After publish the map entry is Ready, so abandon removes nothing; the late Retry only sends a still-waiting caller back through build_action, which returns the published entry.")]
                    pending.published = true;

                    return Ok(Some(resolved));
                }
            }
        }
    }

    fn build_action(&self, key: &OverrideKey) -> BuildAction {
        let action = |entry: &BuiltEntry| match entry {
            BuiltEntry::Ready(resolved) => BuildAction::Ready(Arc::clone(resolved)),
            BuiltEntry::InFlight(flight) => BuildAction::Wait(Arc::clone(flight)),
            BuiltEntry::Failed(error) => BuildAction::Failed(Arc::clone(error)),
        };

        // Fast path: a shared read lock is enough when the key is already built.
        {
            let built = self.built.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = built.get(key) {
                return action(entry);
            }
        }

        // Slow path: take the write lock and recheck before inserting.
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(entry) = built.get(key) {
            return action(entry);
        }

        let flight = Arc::new(BuildFlight::new());
        let _previous = built.insert(key.clone(), BuiltEntry::InFlight(Arc::clone(&flight)));
        drop(built);

        BuildAction::Build(flight)
    }

    // #[gamma::skip(fn_value.unit, stmt.delete_assign, stmt.delete_call, tag = "timeout", reason = "A failure that is not recorded, or whose waiters are not woken, leaves callers waiting on a flight that never finishes, so the suite hangs.")]
    /// Remembers that `key` cannot be built for the rest of this profile's life, and sends its
    /// waiters back to find that out.
    fn fail(&self, key: &OverrideKey, flight: &Arc<BuildFlight>, error: Arc<Error>) {
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(entry) = built.get_mut(key)
            && matches!(entry, BuiltEntry::InFlight(current) if Arc::ptr_eq(current, flight))
        {
            *entry = BuiltEntry::Failed(error);
        }

        drop(built);
        flight.retry();
    }

    // #[gamma::skip(fn_value.unit, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
    fn publish(&self, key: &OverrideKey, flight: &Arc<BuildFlight>, resolved: Arc<Resolved>) {
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(entry) = built.get_mut(key)
            && matches!(entry, BuiltEntry::InFlight(current) if Arc::ptr_eq(current, flight))
        {
            // #[gamma::skip(stmt.delete_assign, tag = "performance-only", reason = "An entry left InFlight hands later callers the completed flight, whose wait returns the same Ready value through its mutex instead of the map's fast path.")]
            *entry = BuiltEntry::Ready(Arc::clone(&resolved));
        }

        drop(built);
        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Without completing the flight, waiters blocked on it are never woken.")]
        flight.complete(resolved);
    }

    // #[gamma::skip(fn_value.unit, cond.always_false, cond.negate, stmt.delete_call, tag = "timeout", reason = "Leaving the abandoned in-flight entry in the map or never signalling retry leaves waiters blocked or re-waiting on a flight that never finishes.")]
    // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "Only the caller that inserted this flight publishes or abandons it, so at abandon time the entry is always this flight.")]
    fn abandon(&self, key: &OverrideKey, flight: &Arc<BuildFlight>) {
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);
        let remove = matches!(built.get(key), Some(BuiltEntry::InFlight(current)) if Arc::ptr_eq(current, flight));

        if remove {
            let _removed = built.remove(key);
        }

        drop(built);
        flight.retry();
    }

    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn wait_for_waiters(&self, key: &OverrideKey, expected: usize) {
        use core::time::Duration;
        use std::time::Instant;

        let flight = {
            let built = self.built.read().unwrap_or_else(PoisonError::into_inner);
            let Some(BuiltEntry::InFlight(flight)) = built.get(key) else {
                panic!("override key has no in-flight build");
            };
            let flight = Arc::clone(flight);
            drop(built);
            flight
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = lock_recover(&flight.state);

        while flight.waiters.load(Ordering::Acquire) < expected {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!(
                    "only {} of {expected} callers waited for the override key",
                    flight.waiters.load(Ordering::Acquire)
                );
            };
            let (next, timeout) = flight
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            assert!(
                !timeout.timed_out() || flight.waiters.load(Ordering::Acquire) >= expected,
                "only {} of {expected} callers waited for the override key",
                flight.waiters.load(Ordering::Acquire)
            );
        }
        drop(state);
    }
}

impl Profile for Layered {
    fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
        self.resolve_for_path(path, &[])
            .map_err(|failure| failure.error)
            .map(|resolved| resolved.expect("with no unusable configurations, resolution never declines a build"))
    }

    fn cache_root(&self) -> Option<&Utf8Path> {
        Some(&self.root)
    }
}

impl BuildFlight {
    #[cfg_attr(
        not(all(loom, feature = "loom")),
        expect(clippy::missing_const_for_fn, reason = "loom's primitives have no const constructors")
    )]
    fn new() -> Self {
        Self {
            state: Mutex::new(BuildState::Running),
            changed: Condvar::new(),

            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Test-only waiter instrumentation, a no-op in production builds; a count starting at one only lets wait_for_waiters release a builder before its last waiter blocks, and that late waiter then reads the entry the builder published, failed, or abandoned exactly as a blocked one would.")]
            #[cfg(any(test, coverage_nightly))]
            waiters: AtomicUsize::new(0),
        }
    }

    // #[gamma::skip(fn_value.none, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
    fn wait(&self) -> Option<Arc<Resolved>> {
        let mut state = lock_recover(&self.state);

        loop {
            match &*state {
                BuildState::Ready(resolved) => {
                    let resolved = Arc::clone(resolved);
                    drop(state);
                    return Some(resolved);
                }
                BuildState::Retry => {
                    drop(state);
                    return None;
                }
                BuildState::Running => state = self.wait_running(state),
            }
        }
    }

    fn wait_running<'a>(&self, state: MutexGuard<'a, BuildState>) -> MutexGuard<'a, BuildState> {
        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Test-only waiter instrumentation: without it wait_for_waiters blocks until its deadline.")]
        self.waiter_started();
        let state = wait_recover(&self.changed, state);
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Test-only waiter instrumentation, a no-op in production builds; wait_for_waiters only waits for the count to reach a minimum.")]
        self.waiter_finished();
        state
    }

    #[cfg(any(test, coverage_nightly))]
    // #[gamma::skip(fn_value.unit, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
    // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "Test-only waiter instrumentation: a count that never rises leaves wait_for_waiters blocked until its deadline.")]
    // #[gamma::skip(literal.int_increment, stmt.delete_call, tag = "equivalent", reason = "Test-only waiter instrumentation, a no-op in production builds; an inflated count or a missed wake-up only changes when wait_for_waiters, which polls with a timeout, releases the builder.")]
    fn waiter_started(&self) {
        let _previous = self.waiters.fetch_add(1, Ordering::Release);
        self.changed.notify_all();
    }

    #[cfg(not(any(test, coverage_nightly)))]
    #[expect(clippy::unused_self, reason = "matches the test instrumentation method")]
    const fn waiter_started(&self) {}

    #[cfg(any(test, coverage_nightly))]
    // #[gamma::skip(fn_value.unit, literal.int_decrement, literal.int_increment, tag = "equivalent", reason = "Test-only waiter instrumentation, a no-op in production builds; wait_for_waiters only waits for the count to reach a minimum before any waiter finishes.")]
    fn waiter_finished(&self) {
        let _previous = self.waiters.fetch_sub(1, Ordering::Release);
    }

    #[cfg(not(any(test, coverage_nightly)))]
    #[expect(clippy::unused_self, reason = "matches the test instrumentation method")]
    const fn waiter_finished(&self) {}

    // #[gamma::skip(fn_value.unit, stmt.delete_assign, stmt.delete_call, tag = "timeout", reason = "Without the Ready state or its notification, waiters stay blocked on a Running flight.")]
    fn complete(&self, resolved: Arc<Resolved>) {
        let mut state = lock_recover(&self.state);
        *state = BuildState::Ready(resolved);
        drop(state);
        self.changed.notify_all();
    }

    // #[gamma::skip(fn_value.unit, stmt.delete_assign, stmt.delete_call, tag = "timeout", reason = "Without the Retry state or its notification, waiters stay blocked on a Running flight.")]
    fn retry(&self) {
        let mut state = lock_recover(&self.state);
        *state = BuildState::Retry;
        drop(state);
        self.changed.notify_all();
    }
}

impl<'a> PendingBuild<'a> {
    const fn new(profile: &'a Layered, key: &'a OverrideKey, flight: Arc<BuildFlight>) -> Self {
        Self {
            profile,
            key,
            flight,
            published: false,
        }
    }
}

impl Drop for PendingBuild<'_> {
    // #[gamma::skip(fn_value.unit, cond.always_false, cond.negate, unary.remove_not, stmt.delete_call, tag = "timeout", reason = "A failed or panicking build that is not abandoned leaves its in-flight entry and waiters blocked forever.")]
    // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "After publish the map entry is Ready, so abandon removes nothing; the late Retry only sends a still-waiting caller back through build_action, which returns the published entry.")]
    fn drop(&mut self) {
        if !self.published {
            self.profile.abandon(self.key, &self.flight);
        }
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_recover<'a, T>(condition: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condition.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

/// How many workers prime profiles on a host reporting `available` parallelism: one when it
/// cannot say, and never more than sixteen.
fn priming_workers(available: std::io::Result<core::num::NonZero<usize>>) -> usize {
    available.map_or(1, core::num::NonZero::get).min(16)
}

/// Expresses `path` relative to `root`, so that a glob written in a configuration file can match.
///
/// An override says `paths = ["docs/**"]`, which is a statement about the project rather than about
/// the machine it is checked out on. Matching it against an absolute path would mean it never
/// matched, and the block would sit in the file doing nothing.
#[must_use]
pub(crate) fn relative_to(root: &Utf8Path, path: &Utf8Path) -> Utf8PathBuf {
    relative_path(root, path).to_owned()
}

/// [`relative_to`] without allocating, for lookups that only borrow the relative path.
#[must_use]
pub(crate) fn relative_path<'a>(root: &Utf8Path, path: &'a Utf8Path) -> &'a Utf8Path {
    path.strip_prefix(root).unwrap_or(path)
}

#[cfg(all(loom, feature = "loom"))]
mod loom_models;
#[cfg(all(loom, feature = "loom"))]
#[doc(hidden)]
pub use loom_models::run_loom_models;

#[cfg(test)]
mod service_regressions {
    use super::*;
    use crate::config::Source;

    fn root() -> Utf8PathBuf {
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services")
    }

    fn checker() -> WordChecker {
        WordChecker::new(
            cargo_spellotron_engine::Dictionary::new("SET UTF-8\n", "1\nword\n").unwrap(),
            cargo_spellotron_engine::Policy::new(),
        )
    }

    #[test]
    fn resolved_inputs_and_project_confinement_survive_construction() {
        let root = root();
        let confined = ProjectRoot::new(&root).unwrap();
        let first = Resolved::new(Arc::new(Config::default()), checker(), [1; 32], Some(confined));
        let second = Resolved::new(Arc::new(Config::default()), checker(), [2; 32], None);
        assert_ne!(first.cache_fingerprint(), second.cache_fingerprint());
        assert!(first.project_root().unwrap().resolve_link("../outside", &root).is_none());
        assert!(second.project_root().is_none());
        let profile = Layered::new(&Layers::new(), root.clone()).unwrap();
        assert_eq!(profile.cache_root(), Some(root.as_path()));
        let built = profile.for_path(&root.join("first.txt")).unwrap();
        assert!(built.project_root().unwrap().resolve_link("../outside", &root).is_none());
    }

    #[test]
    fn priming_resolves_every_key_and_returns_resolution_errors() {
        let profile = Layered::new(&Layers::new(), root()).unwrap();
        let keys = [vec![0], vec![1], vec![2]];
        let seen = Mutex::new(Vec::new());
        profile
            .prime_keys_with(&keys, 3, |key| {
                seen.lock().unwrap().push(key.clone());
                Ok(Arc::new(Resolved::new(Arc::new(Config::default()), checker(), [0; 32], None)))
            })
            .unwrap();
        let mut actual = seen.into_inner().unwrap();
        actual.sort();
        assert_eq!(actual, keys);
        let error = profile
            .prime_keys_with(&[vec![0]], 3, |_| {
                Err(Error::Setting {
                    key: String::from("options.scope"),
                    detail: String::from("invalid scope"),
                })
            })
            .unwrap_err();
        assert!(matches!(error, Error::Setting { key, detail } if key == "options.scope" && detail == "invalid scope"));
        let error = profile
            .prime_keys_with(&keys, 3, |key| {
                Err(Error::Setting {
                    key: String::from("options.scope"),
                    detail: format!("{key:?}"),
                })
            })
            .unwrap_err();
        assert!(matches!(error, Error::Setting { detail, .. } if detail == "[0]"));
    }

    #[test]
    fn a_host_with_one_worker_still_primes_every_key() {
        let profile = Layered::new(&Layers::new(), root()).unwrap();
        let keys = [vec![0], vec![1], vec![2]];
        let seen = Mutex::new(Vec::new());

        let error = profile
            .prime_keys_with(&keys, priming_workers(Ok(core::num::NonZero::<usize>::MIN)), |key| {
                seen.lock().unwrap().push(key.clone());
                Err(Error::Setting {
                    key: String::from("options.scope"),
                    detail: format!("{key:?}"),
                })
            })
            .unwrap_err();

        assert!(matches!(error, Error::Setting { detail, .. } if detail == "[0]"));
        assert_eq!(seen.into_inner().unwrap(), keys, "one worker resolves the keys in order");
    }

    #[test]
    fn priming_uses_the_reported_parallelism_up_to_sixteen_or_one_when_unknown() {
        let reported = |count: usize| Ok(core::num::NonZero::new(count).expect("a positive count"));

        assert_eq!(priming_workers(Err(std::io::Error::other("unknown"))), 1);
        assert_eq!(priming_workers(reported(1)), 1);
        assert_eq!(priming_workers(reported(4)), 4);
        assert_eq!(priming_workers(reported(64)), 16);
    }

    #[test]
    fn priming_two_keys_resolves_both() {
        let profile = Layered::new(&Layers::new(), root()).unwrap();
        let keys = [vec![0], vec![1]];
        let seen = Mutex::new(Vec::new());

        profile
            .prime_keys_with(&keys, 2, |key| {
                seen.lock().unwrap().push(key.clone());
                Ok(Arc::new(Resolved::new(Arc::new(Config::default()), checker(), [0; 32], None)))
            })
            .unwrap();

        let mut actual = seen.into_inner().unwrap();
        actual.sort();
        assert_eq!(actual, keys);
    }

    #[test]
    fn a_pending_resolution_is_fingerprinted_by_its_inputs() {
        let pending = |input_fingerprint| {
            let config = Config::default();
            let inputs = engine::read_inputs(&config, &root(), &mut |_, _| {}).unwrap();
            Resolved::pending(Arc::new(config), inputs, input_fingerprint, None)
        };

        assert_ne!(pending([1; 32]).cache_fingerprint(), pending([2; 32]).cache_fingerprint());
    }

    #[test]
    fn an_eager_profile_builds_its_checker_up_front() {
        let profile = Layered::new(&Layers::new(), root()).unwrap().with_eager_checkers();

        assert!(profile.for_path(&root().join("first.txt")).unwrap().is_built());
    }

    #[test]
    fn checker_fingerprint_validation_propagates_through_a_layered_build() {
        let mut layers = Layers::new();
        layers.push(
            Source::CommandLine,
            toml::from_str("[vocabulary]\ndomain-vocabularies = ['nonexistent-vocabulary']").unwrap(),
        );
        let profile = Layered::new(&layers, root()).unwrap();
        let setting = |result: Result<_, Error>| match result {
            Err(Error::Shared(error)) => match &*error {
                Error::Setting { key, .. } => Some(key.clone()),
                _ => None,
            },
            _ => None,
        };
        assert_eq!(
            setting(profile.for_path(&root().join("first.txt")).map(drop)).as_deref(),
            Some("vocabulary.domain-vocabularies")
        );

        let discovery_failure = || -> Result<(), Error> {
            Err(Error::Setting {
                key: String::from("discovery"),
                detail: String::from("no such path"),
            })
        };
        assert_eq!(
            setting(profile.prime_during(discovery_failure)).as_deref(),
            Some("vocabulary.domain-vocabularies"),
            "a priming failure is reported ahead of a discovery failure"
        );
    }

    #[test]
    fn only_a_profile_with_model_entries_builds_its_checker_up_front() {
        let profile_for = |words: &str| {
            let mut layers = Layers::new();
            layers.push(
                Source::CommandLine,
                toml::from_str(&format!("[vocabulary]\nwords = [{words}]")).unwrap(),
            );
            Layered::new(&layers, root()).unwrap()
        };
        let path = root().join("first.txt");

        let plain = profile_for("'frob'").for_path(&path).unwrap();
        assert!(!plain.is_built());

        let models = profile_for("'frobs > the'").for_path(&path).unwrap();
        assert!(models.is_built());

        let error = profile_for("'frob > nonexistentmodel'").for_path(&path).map(drop).unwrap_err();
        assert!(error.to_string().contains("nonexistentmodel"), "{error}");
    }

    #[test]
    fn priming_alongside_discovery_returns_what_discovery_found() {
        let profile = Layered::new(&Layers::new(), root()).unwrap();

        assert_eq!(profile.prime_during(|| Ok(7)).unwrap(), 7);
        let error = profile
            .prime_during(|| -> Result<(), Error> {
                Err(Error::Setting {
                    key: String::from("discovery"),
                    detail: String::from("no such path"),
                })
            })
            .unwrap_err();
        assert!(matches!(error, Error::Setting { key, .. } if key == "discovery"));
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::{fs, thread};

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Dictionary, Policy, WordChecker};
    use tempfile::TempDir;

    use super::{Fixed, Layered, Profile, relative_to};
    use crate::config::{Config, Layers, RawConfig, Source};
    use crate::{Error, engine, findings_cache};

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "2\nthe\nword\n";

    fn checker() -> WordChecker {
        WordChecker::new(Dictionary::new(AFF, DIC).expect("the fixture dictionary loads"), Policy::new())
    }

    fn resolved() -> super::Resolved {
        super::Resolved::new(Arc::new(Config::default()), checker(), [0; 32], None)
    }

    fn layers(text: &str) -> Layers {
        let raw: RawConfig = toml::from_str(text).expect("the fixture configuration parses");
        let mut layers = Layers::new();

        layers.push(Source::Project(Utf8PathBuf::from("/project/spellotron.toml")), raw);

        layers
    }

    #[test]
    fn a_fixed_profile_answers_the_same_for_every_path() {
        let profile = Fixed::new(Config::default(), checker());

        let first = profile.for_path(Utf8Path::new("a.rs")).expect("settings").config.min_length;
        let second = profile.for_path(Utf8Path::new("b.rs")).expect("settings").config.min_length;

        assert_eq!(first, second);
        assert_eq!(profile.cache_root(), None);
    }

    #[test]
    fn an_invalid_skip_pattern_is_held_and_reported_when_the_ignores_are_asked_for() {
        // The pattern is compiled once, when the checker is built, rather than once per file: a
        // typo in `options.skip-patterns` should be a settings problem, not a per-file crash.
        let config = Config {
            skip_patterns: vec![String::from("(")],
            ..Config::default()
        };
        let profile = Fixed::new(config, checker());

        let resolved = profile.for_path(Utf8Path::new("a.rs")).expect("settings still resolve");
        let error = resolved.ignores().expect_err("the invalid pattern is reported lazily");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "options.skip-patterns"),
            "{error}"
        );
        assert!(error.to_string().contains("valid regular expression"), "{error}");
    }

    #[test]
    fn a_path_is_made_relative_to_the_root_before_it_is_matched() {
        assert_eq!(
            relative_to(Utf8Path::new("/project"), Utf8Path::new("/project/docs/guide.md")),
            Utf8PathBuf::from("docs/guide.md")
        );
    }

    #[test]
    fn a_path_outside_the_root_is_left_as_it_is() {
        assert_eq!(
            relative_to(Utf8Path::new("/project"), Utf8Path::new("/elsewhere/guide.md")),
            Utf8PathBuf::from("/elsewhere/guide.md")
        );
    }

    #[test]
    fn an_override_applies_to_the_files_it_names_and_no_others() {
        let text = "[options]\nmin-length = 3\n\n[[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n";
        let profile = Layered::new(&layers(text), Utf8PathBuf::from("/project")).expect("profile");

        assert_eq!(profile.base().expect("base settings").min_length, 3);

        // The dictionary cannot be built in a test environment, so the settings are what is
        // asserted on; that they are reached at all is the point.
        let resolved = profile.settings_for(Utf8Path::new("/project/docs/guide.md")).expect("settings");

        assert_eq!(resolved.min_length, 9);
        assert_eq!(
            profile
                .settings_for(Utf8Path::new("/project/src/main.rs"))
                .expect("settings")
                .min_length,
            3
        );
    }

    #[test]
    fn fast_resolution_matches_the_provenance_path_and_interns_each_override_set() {
        let text = "[options]\nmin-length = 3\n\n[[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n";
        let layers = layers(text);
        let explained = layers.resolve(Some(Utf8Path::new("docs/guide.md"))).expect("explained");
        let profile = Layered::new(&layers, Utf8PathBuf::from("/project")).expect("profile");

        let first = profile.settings_for(Utf8Path::new("/project/docs/guide.md")).expect("settings");
        let second = profile.settings_for(Utf8Path::new("/project/docs/other.md")).expect("settings");
        let base = profile.settings_for(Utf8Path::new("/project/src/lib.rs")).expect("settings");

        assert_eq!(*first, explained.config);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &base));
    }

    #[test]
    fn checkers_are_interned_by_matched_override_set() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("xx_XX.aff"), AFF).expect("affix");
        fs::write(root.join("xx_XX.dic"), DIC).expect("dictionary");
        let text = format!(
            "[dictionary]\nlanguage = \"xx_XX\"\nsearch-paths = [\"{}\"]\n\
             [[overrides]]\npaths = [\"docs/**\"]\noptions.min-length = 9\n",
            root.as_str().replace('\\', "\\\\")
        );
        let profile = Layered::new(&layers(&text), root.clone()).expect("profile");

        let first = profile.for_path(&root.join("docs/a.md")).expect("resolved");
        let second = profile.for_path(&root.join("docs/b.md")).expect("resolved");

        assert!(Arc::ptr_eq(&first, &second), "files sharing an override set share one resolution");
        assert!(core::ptr::eq(
            first.checker().expect("checker").policy(),
            second.checker().expect("checker").policy()
        ));
    }

    #[test]
    fn checker_fingerprint_uses_the_exact_bytes_observed_during_construction() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("xx_XX.aff"), AFF).expect("affix");
        fs::write(root.join("xx_XX.dic"), DIC).expect("dictionary");
        let words = root.join("words.txt");
        fs::write(&words, "snapshotword\n").expect("word list");
        let config = Config {
            languages: vec![String::from("xx_XX")],
            search_paths: vec![root.clone()],
            word_files: vec![words.clone()],
            ..Config::default()
        };
        let mut fingerprint = findings_cache::CheckerFingerprint::new(&config).expect("fingerprint");

        let built = engine::build_observed(&config, &root, &mut |path, bytes| {
            fingerprint.observe(path, bytes);
            if path == words {
                fs::write(&words, "replacementword\n").expect("deterministic mutation after the observed read");
            }
        })
        .expect("checker");
        let observed = fingerprint.finish();

        assert!(built.accepts("snapshotword"));
        assert!(!built.accepts("replacementword"));
        assert_ne!(
            observed,
            findings_cache::checker_fingerprint(&config, &root).expect("current fingerprint")
        );
        fs::write(&words, "snapshotword\n").expect("restore observed input");
        assert_eq!(
            observed,
            findings_cache::checker_fingerprint(&config, &root).expect("observed fingerprint")
        );
    }

    #[test]
    fn identical_override_keys_have_one_builder() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builds = AtomicUsize::new(0);
        let (started, builder_started) = mpsc::channel();
        let release = Barrier::new(2);

        thread::scope(|scope| {
            let builder = scope.spawn(|| {
                profile.resolve_key_with(&Vec::new(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    started.send(()).expect("builder started");
                    let _released = release.wait();
                    Ok(Some(resolved()))
                })
            });
            builder_started.recv().expect("builder starts");
            let waiters: Vec<_> = (0..7)
                .map(|_| scope.spawn(|| profile.resolve_key_with(&Vec::new(), || unexpected_build(&builds))))
                .collect();
            profile.wait_for_waiters(&Vec::new(), waiters.len());
            let _released = release.wait();

            let _resolved = builder
                .join()
                .expect("builder does not panic")
                .expect("builder succeeds")
                .expect("builder is not skipped");
            for waiter in waiters {
                let _resolved = waiter
                    .join()
                    .expect("waiter does not panic")
                    .expect("waiter succeeds")
                    .expect("waiter is not skipped");
            }
        });

        assert_eq!(builds.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn build_flights_wake_waiters_with_ready_and_retry_outcomes() {
        fn wait_until_blocked(flight: &super::BuildFlight) {
            while flight.waiters.load(Ordering::Acquire) == 0 {
                thread::yield_now();
            }
        }

        thread::scope(|scope| {
            let ready = Arc::new(super::BuildFlight::new());
            let waiter_flight = Arc::clone(&ready);
            let waiter = scope.spawn(move || waiter_flight.wait());
            wait_until_blocked(&ready);
            ready.complete(Arc::new(resolved()));
            assert!(waiter.join().expect("ready waiter does not panic").is_some());

            let retry = Arc::new(super::BuildFlight::new());
            let waiter_flight = Arc::clone(&retry);
            let waiter = scope.spawn(move || waiter_flight.wait());
            wait_until_blocked(&retry);
            retry.retry();
            assert!(waiter.join().expect("retry waiter does not panic").is_none());
        });
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    #[expect(clippy::unnecessary_wraps, reason = "matches the builder closure signature")]
    fn unexpected_build(builds: &AtomicUsize) -> Result<Option<super::Resolved>, Error> {
        let _previous = builds.fetch_add(1, Ordering::Relaxed);
        Ok(Some(resolved()))
    }

    #[test]
    fn distinct_override_keys_build_concurrently() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builders = 16;
        let entered = AtomicUsize::new(0);
        let release = Barrier::new(builders + 1);

        thread::scope(|scope| {
            let workers: Vec<_> = (0..builders)
                .map(|key| {
                    let release = &release;
                    let entered = &entered;
                    let profile = &profile;
                    scope.spawn(move || {
                        profile.resolve_key_with(&vec![key], || {
                            let _previous = entered.fetch_add(1, Ordering::Relaxed);
                            let _released = release.wait();
                            Ok(Some(resolved()))
                        })
                    })
                })
                .collect();
            let _released = release.wait();
            assert_eq!(entered.load(Ordering::Relaxed), builders);
            for worker in workers {
                let _resolved = worker
                    .join()
                    .expect("builder does not panic")
                    .expect("builder succeeds")
                    .expect("builder is not skipped");
            }
        });
    }

    #[test]
    fn a_failed_build_is_remembered_and_shared_with_every_caller() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builds = AtomicUsize::new(0);
        let (started, builder_started) = mpsc::channel();
        let release = Barrier::new(2);

        thread::scope(|scope| {
            let builder = scope.spawn(|| {
                profile.resolve_key_with(&Vec::new(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    started.send(()).expect("builder started");
                    let _released = release.wait();
                    Err(Error::Setting {
                        key: String::from("dictionary.language"),
                        detail: String::from("injected failure"),
                    })
                })
            });
            builder_started.recv().expect("builder starts");
            let waiters: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| profile.resolve_key_with(&Vec::new(), || unexpected_build(&builds))))
                .collect();
            profile.wait_for_waiters(&Vec::new(), waiters.len());
            let _released = release.wait();

            let error = builder
                .join()
                .expect("builder does not panic")
                .expect_err("the injected build fails");
            assert!(error.to_string().contains("injected failure"), "{error}");
            for waiter in waiters {
                let error = waiter
                    .join()
                    .expect("waiter does not panic")
                    .expect_err("waiters share the failure");
                assert!(error.to_string().contains("injected failure"), "{error}");
            }
        });

        let error = profile.resolve_key(&Vec::new()).expect_err("the failure is remembered");
        assert!(error.to_string().contains("injected failure"), "{error}");
        assert_eq!(builds.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_panicking_build_wakes_waiters_and_the_key_can_be_retried() {
        let profile = Layered::new(&layers(""), Utf8PathBuf::from("/project")).expect("profile");
        let builds = AtomicUsize::new(0);
        let (started, builder_started) = mpsc::channel();
        let release = Barrier::new(2);

        thread::scope(|scope| {
            let builder = scope.spawn(|| {
                profile.resolve_key_with(&Vec::new(), || {
                    let _previous = builds.fetch_add(1, Ordering::Relaxed);
                    started.send(()).expect("builder started");
                    let _released = release.wait();
                    panic!("injected checker-build panic");
                })
            });
            builder_started.recv().expect("builder starts");
            let waiters: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        profile.resolve_key_with(&Vec::new(), || {
                            let _previous = builds.fetch_add(1, Ordering::Relaxed);
                            Ok(Some(resolved()))
                        })
                    })
                })
                .collect();
            profile.wait_for_waiters(&Vec::new(), waiters.len());
            let _released = release.wait();

            let _panic = builder.join().expect_err("the injected build panics");
            for waiter in waiters {
                let _resolved = waiter
                    .join()
                    .expect("waiter does not panic")
                    .expect("waiter succeeds")
                    .expect("waiter is not skipped");
            }
        });

        assert_eq!(builds.load(Ordering::Relaxed), 2);
        let _resolved = profile.resolve_key(&Vec::new()).expect("the key remains ready");
    }

    #[test]
    fn malformed_override_selector_errors_are_compiled_once_and_replayed_per_path() {
        let profile = Layered::new(
            &layers("[[overrides]]\npaths = [\"src/a[b\"]\noptions.min-length = 9\n"),
            Utf8PathBuf::from("/project"),
        )
        .expect("the selector error is held for per-path reporting");
        let first = profile
            .settings_for(Utf8Path::new("/project/src/a.rs"))
            .expect_err("invalid selector");
        let second = profile
            .settings_for(Utf8Path::new("/project/src/b.rs"))
            .expect_err("same compiled invalid selector");

        assert_eq!(first.to_string(), second.to_string());
        assert!(first.to_string().contains("overrides.paths"), "{first}");
        let priming = profile
            .prime_paths(&[Utf8PathBuf::from("/project/src/a.rs")])
            .expect_err("priming reports the invalid selector");
        assert_eq!(priming.to_string(), first.to_string());
    }

    #[test]
    fn a_poisoned_build_cache_recovers_without_poisoning_future_entries() {
        let profile = Layered::new(&layers("[options]\nmin-length = 3\n"), Utf8PathBuf::from("/project")).expect("profile");

        let outcome = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = profile.built.write().expect("the cache starts out usable");

                    panic!("failing on purpose while the cache is locked");
                })
                .join()
        });
        assert!(outcome.is_err(), "the thread was meant to fail");

        let resolved = profile
            .for_path(Utf8Path::new("/project/src/main.rs"))
            .expect("the cache lock recovers");

        assert_eq!(resolved.config.min_length, 3);
    }

    #[test]
    fn a_settings_cache_a_panicking_thread_left_locked_is_reported_rather_than_panicking_again() {
        // The settings cache is a separate lock from the checker cache, so a thread that panics
        // while resolving settings has to be handled the same way rather than poisoning silently
        // and panicking every caller after it.
        let profile = Layered::new(&layers("[options]\nmin-length = 3\n"), Utf8PathBuf::from("/project")).expect("profile");

        let outcome = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _guard = profile.settings.lock().expect("the cache starts out usable");

                    panic!("failing on purpose while the settings cache is locked");
                })
                .join()
        });
        assert!(outcome.is_err(), "the thread was meant to fail");

        let error = profile
            .settings_for(Utf8Path::new("/project/src/main.rs"))
            .expect_err("the settings cache is poisoned");

        assert!(
            matches!(&error, Error::Setting { key, detail } if key == "overrides" && detail == "a thread failed while resolving the settings for a file"),
            "{error}"
        );
        let priming = profile
            .prime_paths(&[Utf8PathBuf::from("/project/src/main.rs")])
            .expect_err("priming reports the poisoned settings cache");
        assert_eq!(priming.to_string(), error.to_string());

        let failure = profile
            .resolve_for_path(Utf8Path::new("/project/src/main.rs"), &[])
            .expect_err("resolution reports the poisoned settings cache");

        assert!(failure.config.is_none());
        assert!(
            matches!(&failure.error, Error::Setting { key, .. } if key == "overrides"),
            "{}",
            failure.error
        );
    }

    #[test]
    fn a_checker_that_fails_to_build_reports_the_same_failure_to_every_caller() {
        let config = Config {
            languages: vec![String::from("broken")],
            search_paths: vec![Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services/malformed")],
            use_builtin_english_dictionary: false,
            use_builtin_english_corrections: false,
            use_system_dictionaries: false,
            ..Config::default()
        };
        let inputs = engine::read_inputs(&config, Utf8Path::new(env!("CARGO_MANIFEST_DIR")), &mut |_, _| {})
            .expect("reading a dictionary does not parse it");
        let resolved = super::Resolved::pending(Arc::new(config), inputs, [0; 32], None);

        let Err(Error::Shared(first)) = resolved.checker() else {
            panic!("the malformed dictionary cannot be parsed");
        };
        let Err(Error::Shared(second)) = resolved.checker() else {
            panic!("the remembered failure is returned again");
        };

        assert!(matches!(&*first, Error::Engine(_)), "{first}");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn paths_primed_together_under_the_same_settings_share_one_resolution() {
        let profile = Layered::new(&layers("[options]\nmin-length = 3\n"), Utf8PathBuf::from("/project")).expect("profile");
        let first = Utf8PathBuf::from("/project/src/a.rs");
        let second = Utf8PathBuf::from("/project/src/b.rs");

        profile
            .prime_paths(&[first.clone(), second.clone()])
            .expect("the shared settings resolve");

        let first = profile.for_path(&first).expect("primed settings");
        let second = profile.for_path(&second).expect("primed settings");
        assert!(Arc::ptr_eq(&first, &second));
    }
}
