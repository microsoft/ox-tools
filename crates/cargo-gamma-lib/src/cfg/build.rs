// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What the build cargo will actually run compiles for.
//!
//! `rustc --print cfg` answers about the compiler's own host under its own defaults, and that is
//! not the build a run measures. Cargo is asked for a target, for a profile and with whatever
//! `RUSTFLAGS` the environment or the cargo configuration hold, and every one of those changes
//! which `#[cfg(...)]` predicates hold. Discovery that ignored them would classify target-only,
//! release-only or `--cfg`-gated code as absent and drop its mutants from the population, which
//! raises the score by removing the code nobody tested.
//!
//! So the settings are resolved here, from the same places cargo reads them, and handed to the
//! probe as command-line flags — because `rustc` itself does not read `RUSTFLAGS`, which is a
//! Cargo-facing variable, and inheriting it changes nothing at all.
//!
//! Compiler cfg and host probes are trusted, unbounded discovery setup. They are not campaign-owned
//! process trees and do not observe build deadlines or cooperative cancellation.

use std::process::Command;
use std::{env, fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_gamma_engine::cfg::{CfgSet, Verdict};
use toml::{Table, Value};

use crate::HashMap;

/// A compiler-wrapper configuration and whether Cargo Gamma may safely interpose around it.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum RustcWrapperChain {
    /// Leave malformed configuration to Cargo rather than select a different executable.
    StandDown,
    /// The resolved outer wrapper, retaining bare executable names for Cargo's PATH lookup.
    Interpose(Option<std::ffi::OsString>),
}

#[cfg(test)]
thread_local! {
    static TEST_RUSTC_WRAPPER_CHAIN: std::cell::RefCell<Option<RustcWrapperChain>> = const { std::cell::RefCell::new(None) };
}

/// Overrides [`rustc_wrapper_chain`] on the current thread for deterministic unit tests.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) fn with_rustc_wrapper_chain<T>(chain: RustcWrapperChain, body: impl FnOnce() -> T) -> T {
    struct Reset(Option<RustcWrapperChain>);

    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_RUSTC_WRAPPER_CHAIN.with_borrow_mut(|slot| {
                *slot = self.0.take();
            });
        }
    }

    let previous = TEST_RUSTC_WRAPPER_CHAIN.with_borrow_mut(|slot| slot.replace(chain));
    let _reset = Reset(previous);
    body()
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) fn rustc_wrapper_chain(root: &Utf8Path) -> RustcWrapperChain {
    #[cfg(test)]
    if let Some(chain) = TEST_RUSTC_WRAPPER_CHAIN.with_borrow(Clone::clone) {
        return chain;
    }

    rustc_wrapper_chain_using(root, |name| env::var_os(name), &Environment::ambient())
}

/// Cargo child-environment names and their declaring files, including included configuration.
pub(crate) fn cargo_config_environment(root: &Utf8Path) -> crate::Result<Vec<(String, Utf8PathBuf)>> {
    cargo_config_environment_for(root, [])
}

pub(crate) fn cargo_config_environment_for<'a>(
    root: &Utf8Path,
    overrides: impl IntoIterator<Item = (&'a std::ffi::OsStr, Option<&'a std::ffi::OsStr>)>,
) -> crate::Result<Vec<(String, Utf8PathBuf)>> {
    let environment = Environment {
        cargo_home: Some(effective_cargo_home(overrides)?),
        ..Environment::default()
    };
    cargo_config_environment_at(root, &environment, &read_file, &crate::paths::physical)
}

fn effective_cargo_home<'a>(
    overrides: impl IntoIterator<Item = (&'a std::ffi::OsStr, Option<&'a std::ffi::OsStr>)>,
) -> crate::Result<Utf8PathBuf> {
    cargo_home_for(
        overrides,
        |name| env::var_os(name),
        || native_cargo_home_with(cargo_gamma_unsafe::home::native_home_dir),
    )
}

fn native_cargo_home_with(
    lookup: impl FnOnce() -> Result<std::path::PathBuf, cargo_gamma_unsafe::PlatformError>,
) -> crate::Result<std::path::PathBuf> {
    lookup().map_err(|cause| crate::error::error!("could not resolve Cargo's user home").caused_by(cause))
}

fn cargo_home_for<'a>(
    overrides: impl IntoIterator<Item = (&'a std::ffi::OsStr, Option<&'a std::ffi::OsStr>)>,
    mut inherited: impl FnMut(&str) -> Option<std::ffi::OsString>,
    native_home: impl FnOnce() -> crate::Result<std::path::PathBuf>,
) -> crate::Result<Utf8PathBuf> {
    let overrides: std::collections::BTreeMap<_, _> = overrides
        .into_iter()
        .map(|(name, value)| {
            #[cfg(windows)]
            let name = name.to_ascii_uppercase();
            #[cfg(not(windows))]
            let name = name.to_owned();
            (name, value)
        })
        .collect();
    cargo_home_with(
        |name| match overrides.get(std::ffi::OsStr::new(name)) {
            Some(value) => value.map(std::ffi::OsStr::to_owned),
            None => inherited(name),
        },
        native_home,
    )
}

fn cargo_home_with(
    mut get: impl FnMut(&str) -> Option<std::ffi::OsString>,
    home: impl FnOnce() -> crate::Result<std::path::PathBuf>,
) -> crate::Result<Utf8PathBuf> {
    let path = if let Some(path) = get("CARGO_HOME").filter(|path| !path.is_empty()) {
        std::path::PathBuf::from(path)
    } else {
        #[cfg(windows)]
        let key = "USERPROFILE";
        #[cfg(not(windows))]
        let key = "HOME";
        get(key)
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .map_or_else(home, Ok)?
            .join(".cargo")
    };
    Utf8PathBuf::from_path_buf(path).map_err(|path| {
        crate::error::error!("Cargo home is not UTF-8; select a UTF-8 CARGO_HOME before running cargo-gamma")
            .caused_by(env::VarError::NotUnicode(path.into_os_string()))
    })
}

fn cargo_config_environment_at(
    root: &Utf8Path,
    environment: &Environment,
    read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>,
    identity: &impl Fn(&Utf8Path) -> crate::Result<Utf8PathBuf>,
) -> crate::Result<Vec<(String, Utf8PathBuf)>> {
    cargo_config_environment_in(CargoConfig::load(&identity(root)?, environment, read), read, identity)
}

fn cargo_config_environment_in(
    config: CargoConfig,
    read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>,
    identity: &impl Fn(&Utf8Path) -> crate::Result<Utf8PathBuf>,
) -> crate::Result<Vec<(String, Utf8PathBuf)>> {
    let mut pending = std::collections::VecDeque::from(config.tables);
    let mut visited = crate::HashSet::default();
    let mut variables = Vec::new();
    while let Some((table, origin)) = pending.pop_front() {
        if let Some(environment) = table.get("env").and_then(Value::as_table) {
            variables.extend(environment.keys().map(|name| (name.clone(), origin.clone())));
        }
        let Some(includes) = table.get("include").and_then(Value::as_array) else {
            continue;
        };
        for include in includes {
            let Some(path) = include.as_str().or_else(|| include.get("path").and_then(Value::as_str)) else {
                continue;
            };
            let path = origin.with_file_name(path);
            let optional = include.get("optional").and_then(Value::as_bool) == Some(true);
            let bytes = match read(&path) {
                Ok(bytes) => bytes,
                Err(cause) if optional && cause.kind() == io::ErrorKind::NotFound => continue,
                Err(cause) => {
                    return Err(crate::error::error!("could not read included Cargo configuration `{path}`").caused_by(cause));
                }
            };
            if !visited.insert(identity(&path)?) {
                continue;
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|cause| crate::error::error!("included Cargo configuration `{path}` is not UTF-8").caused_by(cause))?;
            let table = toml::from_str(text)
                .map_err(|cause| crate::error::error!("could not parse included Cargo configuration `{path}`").caused_by(cause))?;
            pending.push_back((table, path));
        }
    }
    Ok(variables)
}

fn rustc_wrapper_chain_using(
    root: &Utf8Path,
    get: impl FnMut(&str) -> Option<std::ffi::OsString>,
    environment: &Environment,
) -> RustcWrapperChain {
    rustc_wrapper_chain_in(root, environment_wrapper(get), environment, &read_file)
}

fn environment_wrapper(mut get: impl FnMut(&str) -> Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
    get("RUSTC_WRAPPER").or_else(|| get("CARGO_BUILD_RUSTC_WRAPPER"))
}

fn rustc_wrapper_chain_in(
    root: &Utf8Path,
    outer: Option<std::ffi::OsString>,
    environment: &Environment,
    read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>,
) -> RustcWrapperChain {
    configured_wrapper_chain(outer, || CargoConfig::load(root, environment, read).tables)
}

fn configured_wrapper_chain(outer: Option<std::ffi::OsString>, tables: impl FnOnce() -> Vec<(Table, Utf8PathBuf)>) -> RustcWrapperChain {
    if let Some(outer) = outer {
        return RustcWrapperChain::Interpose((!outer.is_empty()).then_some(outer));
    }

    // Cargo selects wrappers from its original environment/configuration, not its child-only
    // [env] table. Its workspace wrapper stays in the forwarded argv, inside this outer wrapper.
    for (table, origin) in &tables() {
        let Some(value) = lookup(table, &["build", "rustc-wrapper"]) else {
            continue;
        };
        let Some(value) = value.as_str() else {
            return RustcWrapperChain::StandDown;
        };
        if value.is_empty() {
            return RustcWrapperChain::Interpose(None);
        }
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "contains treats both separators as unordered, pure membership alternatives.")]
        let program = if value.contains(['/', '\\']) {
            // Cargo anchors relative paths to the parent of the config directory; bare names use PATH.
            // https://doc.rust-lang.org/cargo/reference/config.html#config-relative-paths
            let Some(directory) = origin.parent().and_then(|path| path.parent()) else {
                return RustcWrapperChain::StandDown;
            };
            directory.join(value).into_std_path_buf().into_os_string()
        } else {
            value.into()
        };
        return RustcWrapperChain::Interpose(Some(program));
    }
    RustcWrapperChain::Interpose(None)
}

/// How many `inherits` hops a profile chain may take before it is called malformed.
const PROFILE_DEPTH: usize = 16;

/// The parts of a cargo build that decide which configuration predicates hold.
///
/// Built by [`Build::resolve`] from the settings cargo will read, or by
/// [`CargoOptions::cfg_build`](crate::exec::CargoOptions::cfg_build) from the options the run will
/// build with, so that discovery and the build cannot describe different compilations.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Build {
    /// The target triple cargo will compile for, or `None` for the compiler's host.
    pub target: Option<String>,

    /// The custom predicates `--cfg` puts in force, as `loom` or `flavor="x"`.
    pub cfgs: Vec<String>,

    /// The codegen options that change which predicates hold, as `target-feature=+avx2`.
    ///
    /// Only the ones that decide a `cfg` are carried. A probe handed the whole of `RUSTFLAGS`
    /// would fail on the first nightly-only or lint-shaped flag in it and take the entire
    /// evaluation down with it, which costs far more than the predicates it would have refined.
    pub codegen: Vec<String>,

    /// Whether `debug_assertions` holds, or `None` when nothing consulted here can say.
    ///
    /// `None` is not "off". A profile whose chain cannot be followed leaves both halves of
    /// `#[cfg(debug_assertions)]` in the population rather than deleting one of them on a guess.
    pub debug_assertions: Option<bool>,

    /// Names some configuration puts in force under conditions this cannot evaluate.
    ///
    /// A `--cfg` in a `[target.'cfg(…)'.rustflags]` table applies only when its own predicate
    /// holds, and that predicate is about the very target being resolved. Rather than decide it,
    /// the name is left unanswerable, which keeps the code it gates mutable.
    pub undecided: Vec<String>,

    /// Whether the build compiles for more than one target at once.
    ///
    /// One set of predicates cannot describe two targets, so this suppresses evaluation entirely
    /// rather than describing whichever target happened to be written first.
    pub several_targets: bool,
}

impl Build {
    /// Works out what cargo will compile, for a workspace at `root`.
    ///
    /// `profile` and `extra` are the run's own `--profile` and passthrough cargo arguments, which
    /// outrank the configuration files. Everything else comes from where cargo would read it: the
    /// `CARGO_BUILD_TARGET`, `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS` variables, the
    /// `.cargo/config.toml` files above the workspace, and the profile tables in the workspace
    /// manifest.
    ///
    /// Nothing here fails. A file that cannot be read or parsed simply says nothing, and what it
    /// would have said is either supplied by a file further out or left unanswered.
    #[must_use]
    pub fn resolve(root: &Utf8Path, profile: Option<&str>, extra: &[String]) -> Self {
        Self::resolve_in(root, profile, extra, &Environment::ambient(), &read_file)
    }

    /// Resolves against explicit environment and file inputs.
    ///
    /// The variables cargo reads are taken as a value so tests need not write the process
    /// environment.
    fn resolve_in(
        root: &Utf8Path,
        profile: Option<&str>,
        extra: &[String],
        environment: &Environment,
        read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>,
    ) -> Self {
        let config = CargoConfig::load(root, environment, read);
        let (target, several_targets) = target(extra, environment, &config);
        let (flags, undecided) = rustflags(environment, &config, target.as_deref());
        let profile = named_profile(extra).or_else(|| profile.map(ToOwned::to_owned));

        Self {
            debug_assertions: assertions(&flags).or_else(|| {
                let manifest = read_table(&root.join("Cargo.toml"), read);
                profile_assertions_with_manifest(&config, profile.as_deref(), manifest.as_ref())
            }),
            cfgs: valued(&flags, "--cfg"),
            codegen: codegen(&flags),
            target,
            undecided,
            several_targets,
        }
    }

    /// Everything [`Self::resolve`] reads other than the run's own `--profile` and passthrough
    /// arguments.
    ///
    /// Named here, beside the code that reads them, because another module has to know this set:
    /// the run record decides whether a cached "this mutant does not compile" was reached under the
    /// same build, and a second list of build inputs kept over there would fall behind this one
    /// without anything failing. When it did, unviability would be carried across a change that
    /// decides what compiles, and a mutant withheld from the denominator on that basis turns a gap
    /// in the suite into a better score. Anything the resolution learns to read belongs here.
    #[cfg_attr(
        not(any(test, feature = "internals")),
        expect(
            dead_code,
            reason = "the list exists to be compared against, not to be read: its only consumer is \
                      the invariant test that fails when the resolution learns to read an input \
                      nobody added here, so it is live only where that test can see it"
        )
    )]
    pub const INPUTS: &'static [&'static str] = &[
        "CARGO_BUILD_TARGET",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_TARGET_<triple>_RUSTFLAGS",
        "CARGO_HOME",
        "cargo config files",
        "build.target",
        "build.rustflags",
        "target.*.rustflags",
        "profile.*",
    ];

    /// The triples the command line and the environment ask for, in cargo's precedence order.
    ///
    /// Split out of the resolution for the run record, which has to key what it cached on the
    /// target it was built for and cannot call [`Self::resolve`]: that needs a workspace root, and
    /// the record's context is settled before the workspace has been located. The configured
    /// `build.target` is not consulted here for exactly that reason — it lives in a file, so the
    /// record covers it through [`Self::settings`] instead.
    ///
    /// Several triples come back as several rather than as one answer, because a build for two
    /// targets is one no single set of predicates describes and a caller has to be able to tell
    /// that apart from a build for one.
    #[must_use]
    pub fn requested_targets(extra: &[String], configured: Option<&str>) -> Vec<String> {
        let mut named = valued(extra, "--target");

        if named.is_empty() {
            named = configured.map(ToOwned::to_owned).into_iter().collect();
        }

        named.sort();
        named.dedup();

        named
    }

    /// The values of the [`Self::INPUTS`] that live in files, rendered so a change moves the bytes.
    ///
    /// The variables are left out because a caller that digests this has the environment in hand
    /// already; what it cannot see without a root is the workspace. Rendered as named parts rather
    /// than as a resolved [`Build`] because the resolution collapses its inputs — a `--cfg` in a
    /// table this build does not read comes back as one undecided name whatever the flag was, and a
    /// profile body reached through `inherits` is folded into a single boolean — so two genuinely
    /// different configurations can resolve to the same value. What is wanted here is noticing the
    /// change, and the settings themselves are cheaper to be right about than their consequences.
    ///
    /// Deliberately over-inclusive: every profile table is rendered, not the one profile this run
    /// builds, and every target table, not the ones whose predicate holds. Being over-inclusive
    /// costs a cache that could have been kept, which costs time; being under-inclusive costs a
    /// mutant that is silently dropped from the denominator.
    #[must_use]
    pub fn settings(root: &Utf8Path) -> Vec<String> {
        Self::settings_in(root, &Environment::ambient(), &read_file)
    }

    /// Reads the settings against a given environment, so the tests do not depend on the ambient
    /// one; see [`Self::resolve_in`].
    fn settings_in(root: &Utf8Path, environment: &Environment, read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>) -> Vec<String> {
        let config = CargoConfig::load(root, environment, read);
        let mut parts = Vec::new();

        // Cargo configurations can set far more than the predicates this resolver projects. The
        // run record must still notice every one: `[env]`, wrappers and future Cargo keys can
        // change the build or test process without changing a selected `build.*` value.
        parts.extend(config.sources.iter().cloned());

        if let Some(target) = config.string(&["build", "target"]) {
            parts.push(format!("build.target={target}"));
        }

        for flag in config.strings(&["build", "rustflags"]) {
            parts.push(format!("build.rustflags={flag}"));
        }

        for table in config.keys(&["target"]) {
            for flag in config.strings(&["target", &table, "rustflags"]) {
                parts.push(format!("target.{table}.rustflags={flag}"));
            }
        }

        // Whole tables rather than the keys the profile chain happens to follow, and one part per
        // file rather than a merged view, because the merge is the resolution's business: a key
        // that moves from one file to another changes which of them wins, and a reader that only
        // kept the winner could not see that it had.
        let manifest = read_table(&root.join("Cargo.toml"), read);

        for table in config.tables.iter().map(|(table, _origin)| table).chain(manifest.as_ref()) {
            if let Some(profiles) = table.get("profile") {
                parts.push(format!("profile={profiles}"));
            }
        }

        parts
    }

    /// The `rustc` command line that answers which predicates hold for this build.
    pub(super) fn probe_args(&self) -> Vec<String> {
        let mut args = vec!["--print".to_owned(), "cfg".to_owned()];

        if let Some(target) = self.target.as_ref() {
            args.push("--target".to_owned());
            args.push(target.clone());
        }

        if let Some(on) = self.debug_assertions {
            args.push("-C".to_owned());
            args.push(format!("debug-assertions={}", if on { "on" } else { "off" }));
        }

        for option in &self.codegen {
            args.push("-C".to_owned());
            args.push(option.clone());
        }

        for predicate in &self.cfgs {
            args.push("--cfg".to_owned());
            args.push(predicate.clone());
        }

        args
    }
}

/// The environment variables cargo reads that decide what a build compiles.
#[derive(Clone, Debug, Default)]
struct Environment {
    /// `CARGO_BUILD_TARGET`, the variable spelling of `build.target`.
    target: Option<String>,

    /// `CARGO_ENCODED_RUSTFLAGS`, whose entries are separated by unit separators.
    encoded_rustflags: Option<String>,

    /// `RUSTFLAGS`, whose entries are separated by spaces.
    rustflags: Option<String>,

    /// `CARGO_BUILD_RUSTFLAGS`, the variable spelling of `build.rustflags`.
    build_rustflags: Option<String>,

    /// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`, the variable spelling of `target.<triple>.rustflags`.
    ///
    /// Keyed by the variable's own triple component rather than by the triple, because the mapping
    /// from a config key to a variable name loses information — `-` and `.` both become `_` — and
    /// cannot be run backwards. A lookup normalizes the triple it holds the same way instead.
    target_rustflags: HashMap<String, String>,

    /// Where the user-wide cargo configuration lives.
    cargo_home: Option<Utf8PathBuf>,
}

#[cfg(any(test, feature = "internals"))]
thread_local! {
    static AMBIENT_ENVIRONMENT: core::cell::RefCell<Option<Environment>> = const { core::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "internals"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn with_empty_environment<T>(operation: impl FnOnce() -> T) -> T {
    struct Reset(Option<Environment>);
    impl Drop for Reset {
        fn drop(&mut self) {
            AMBIENT_ENVIRONMENT.with_borrow_mut(|slot| *slot = self.0.take());
        }
    }
    let previous = AMBIENT_ENVIRONMENT.with_borrow_mut(|slot| slot.replace(Environment::default()));
    let _reset = Reset(previous);
    operation()
}

impl Environment {
    /// The variable-spelled rustflags for a triple, if the environment sets them.
    fn target_flags(&self, triple: &str) -> Option<&str> {
        self.target_rustflags.get(&variable_component(triple)).map(String::as_str)
    }

    /// Reads the variables this process was launched with.
    fn ambient() -> Self {
        #[cfg(any(test, feature = "internals"))]
        if let Some(environment) = AMBIENT_ENVIRONMENT.with_borrow_mut(Option::take) {
            return environment;
        }
        Self::read(
            |name| env::var(name),
            env::vars_os().filter_map(|(name, _value)| name.into_string().ok()),
        )
    }

    /// Reads the variables, given a lookup and the names the environment holds.
    ///
    /// The names are needed as well as the lookup because one of the variables cargo reads has a
    /// name this cannot know in advance: `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` names its own triple,
    /// and the triple in force is not settled until the configuration has been read.
    fn read(mut get: impl FnMut(&str) -> Result<String, env::VarError>, names: impl IntoIterator<Item = String>) -> Self {
        #[cfg(windows)]
        let home_key = "USERPROFILE";
        #[cfg(not(windows))]
        let home_key = "HOME";
        let home = get("CARGO_HOME")
            .ok()
            .filter(|home| !home.is_empty())
            .map(Utf8PathBuf::from)
            .or_else(|| {
                get(home_key)
                    .ok()
                    .filter(|home| !home.is_empty())
                    .map(|home| Utf8PathBuf::from(home).join(".cargo"))
            });

        let target = get("CARGO_BUILD_TARGET").ok();
        let encoded_rustflags = get("CARGO_ENCODED_RUSTFLAGS").ok();
        let rustflags = get("RUSTFLAGS").ok();
        let build_rustflags = get("CARGO_BUILD_RUSTFLAGS").ok();

        let target_rustflags = names
            .into_iter()
            .filter_map(|name| {
                let component = name.strip_prefix("CARGO_TARGET_")?.strip_suffix("_RUSTFLAGS")?.to_owned();

                Some((component, get(&name).ok()?))
            })
            .collect();

        Self {
            target,
            encoded_rustflags,
            rustflags,
            build_rustflags,
            target_rustflags,
            cargo_home: home,
        }
    }
}

/// The cargo configuration files that apply to a build under `dir`, nearest first.
///
/// Cargo reads `.cargo/config.toml` from the directory it runs in and every directory above it,
/// then the user-wide file. A setting from a nearer file wins, and array-valued settings are
/// joined, which is what this preserves by keeping the files in order rather than merging them.
///
/// Each directory contributes only its first matching file: Cargo gives `config` precedence over
/// `config.toml` in both the project hierarchy and Cargo home.
#[derive(Debug, Default)]
struct CargoConfig {
    tables: Vec<(Table, Utf8PathBuf)>,
    sources: Vec<String>,
}

impl CargoConfig {
    fn load(dir: &Utf8Path, environment: &Environment, read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>) -> Self {
        let mut config = Self::default();
        let mut at = Some(dir);

        while let Some(directory) = at {
            for name in ["config", "config.toml"] {
                let path = directory.join(".cargo").join(name);
                if config.include(&path, read) {
                    break;
                }
            }

            // #[gamma::skip(stmt.delete_assign, reason = "without advancing to the parent this loop is intrinsically nonterminating; the mutation runner observes that only as its timeout")]
            at = directory.parent();
        }

        if let Some(home) = environment.cargo_home.as_ref().map(|home| dir.join(home))
            && !cargo_home_was_walked(dir, &home)
        {
            for name in ["config", "config.toml"] {
                let path = home.join(name);
                if config.include(&path, read) {
                    break;
                }
            }
        }

        config
    }

    /// Reads one Cargo configuration as both a parsed resolver input and opaque record input.
    ///
    /// A syntactically invalid file still changes Cargo's behavior by making the build fail, so
    /// its bytes must invalidate a prior successful record even though no table can be resolved.
    fn include(&mut self, path: &Utf8Path, read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>) -> bool {
        let bytes = match read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(error) => {
                self.sources.push(format!("cargo-config:{path}:unreadable:{:?}", error.kind()));
                return true;
            }
        };

        self.sources.push(format!("cargo-config:{path}:{}", blake3::hash(&bytes).to_hex()));

        if let Ok(text) = core::str::from_utf8(&bytes)
            && let Ok(table) = toml::from_str(text)
        {
            self.tables.push((table, path.to_owned()));
        }

        true
    }

    /// The nearest file's value for a dotted key, when it is a string.
    fn string(&self, path: &[&str]) -> Option<&str> {
        self.tables.iter().find_map(|(table, _origin)| lookup(table, path)?.as_str())
    }

    /// Every file's value for a dotted key, as the list of strings cargo would join them into.
    ///
    /// A cargo configuration key of this shape accepts either one string or a list of them, and
    /// the lists in several files are concatenated rather than shadowing one another.
    fn strings(&self, path: &[&str]) -> Vec<String> {
        self.tables
            .iter()
            .filter_map(|(table, _origin)| lookup(table, path))
            .flat_map(|value| match value {
                Value::String(one) => vec![one.clone()],
                Value::Array(many) => many.iter().filter_map(|entry| entry.as_str().map(ToOwned::to_owned)).collect(),
                _other => Vec::new(),
            })
            .collect()
    }

    /// The keys of a table, across every file that declares one, nearest first.
    fn keys(&self, path: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = self
            .tables
            .iter()
            .filter_map(|(table, _origin)| lookup(table, path)?.as_table())
            .flat_map(|table| table.keys().cloned())
            .collect();

        names.sort();
        names.dedup();
        names
    }
}

/// Whether the upward `.cargo` search already visited this Cargo home.
fn cargo_home_was_walked(dir: &Utf8Path, home: &Utf8Path) -> bool {
    home.file_name() == Some(".cargo") && home.parent().is_some_and(|parent| dir.starts_with(parent))
}

/// Reads a TOML file, or nothing at all when it is absent or malformed.
fn read_table(path: &Utf8Path, read: &impl Fn(&Utf8Path) -> io::Result<Vec<u8>>) -> Option<Table> {
    let bytes = read(path).ok()?;
    let text = core::str::from_utf8(&bytes).ok()?;

    toml::from_str(text).ok()
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn read_file(path: &Utf8Path) -> io::Result<Vec<u8>> {
    fs::read(path.as_std_path())
}

/// Follows a dotted key through nested tables.
fn lookup<'table>(table: &'table Table, path: &[&str]) -> Option<&'table Value> {
    let (last, leading) = path.split_last()?;
    let mut at = table;

    for name in leading {
        at = at.get(*name)?.as_table()?;
    }

    at.get(*last)
}

/// The target triple the build compiles for, and whether there is more than one of them.
///
/// `--target` on the command line outranks `CARGO_BUILD_TARGET`, which outranks `build.target`,
/// exactly as cargo orders them.
fn target(extra: &[String], environment: &Environment, config: &CargoConfig) -> (Option<String>, bool) {
    let mut named = Build::requested_targets(extra, environment.target.as_deref());

    if named.is_empty() {
        named = config.strings(&["build", "target"]);
    }

    // #[gamma::skip(iter.remove_sort, reason = "sorting only makes equal targets adjacent before `dedup`; zero, one, or several distinct targets is unchanged because an all-equal input is already adjacent")]
    named.sort();
    named.dedup();

    match named.len() {
        0 => (None, false),
        1 => (named.pop(), false),
        _several => (None, true),
    }
}

/// The rustc flags cargo will pass, and the names it may pass under a predicate of its own.
///
/// Cargo takes these from the first source that has anything to say, rather than merging them:
/// `CARGO_ENCODED_RUSTFLAGS`, then `RUSTFLAGS`, then the target tables — the triple's own joined
/// with every `cfg(…)` table whose predicate holds for that target, as cargo joins them — then
/// `build.rustflags`, whose environment spelling `CARGO_BUILD_RUSTFLAGS` shares that last slot
/// because it is the same setting written another way.
///
/// A target table this build does not read decides nothing, and what it *would* have decided is
/// reported as unanswerable rather than answered from a lower slot: a `--cfg` name, and equally a
/// `-C debug-assertions`, `-C panic` or `-C target-feature`, each settles a predicate, and letting
/// the profile chain or the compiler's own default answer instead describes a different
/// compilation from the one cargo will run.
fn rustflags(environment: &Environment, config: &CargoConfig, target: Option<&str>) -> (Vec<String>, Vec<String>) {
    let tables = target_tables(config, target, environment);
    let joined: Vec<String> = tables
        .iter()
        .filter(|(applies, _flags)| *applies == Verdict::Yes)
        .flat_map(|(_applies, flags)| flags.iter().cloned())
        .collect();

    let ambient = environment
        .encoded_rustflags
        .as_ref()
        .map(|encoded| {
            encoded
                .split('\u{1f}')
                .filter(|flag| !flag.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .or_else(|| environment.rustflags.as_ref().map(|flags| split(flags)));

    // Whether the tables are the source in force decides both the flags and what is left hanging:
    // a table whose flags this build really passes has answered its own names, and every other
    // table has not.
    let reading_tables = ambient.is_none() && !joined.is_empty();

    let chosen = ambient
        .or_else(|| reading_tables.then(|| joined.clone()))
        .or_else(|| environment.build_rustflags.as_ref().map(|flags| split(flags)))
        .or_else(|| {
            let flags = config.strings(&["build", "rustflags"]);

            (!flags.is_empty()).then_some(flags)
        })
        .unwrap_or_default();

    let mut undecided: Vec<String> = Vec::new();

    for (applies, flags) in &tables {
        if reading_tables && *applies == Verdict::Yes {
            continue;
        }

        undecided.extend(decided_names(flags));
    }

    // #[gamma::skip(iter.remove_sort, reason = "the only consumer collects these names into a HashSet, so their order cannot affect cfg evaluation")]
    undecided.sort();
    undecided.dedup();

    (chosen, undecided)
}

/// Every `[target.…]` table's rustflags, paired with whether they are in force for this build.
///
/// A table named by a triple is in force when that triple is the one being built; a table named by
/// a `cfg(…)` predicate is in force when the predicate holds for it, which is a question about the
/// target and so is put to `rustc`. Asking costs one process, and only for a workspace that
/// actually writes such a table — but not asking means either applying flags that are not in force
/// or ignoring flags that are, and both describe a compilation cargo will not run.
///
/// The probe answers about the bare target rather than about the target as these very flags will
/// leave it, which is the circularity cargo has too. A predicate that turns on a name some
/// rustflag sets is therefore answered `Unknown`, and the table it names is left unread and
/// unanswerable rather than resolved on a guess.
// #[gamma::skip(all, reason = "Cargo target-table precedence is covered through resolved cfg sets; when multiple aliases name the same table their first and last values are identical")]
fn target_tables(config: &CargoConfig, target: Option<&str>, environment: &Environment) -> Vec<(Verdict, Vec<String>)> {
    let names = config.keys(&["target"]);
    let asked_about = names.first().or_else(|| environment.target_rustflags.keys().next()).is_some();
    let triple = || target.or_else(|| host_triple(config, asked_about, host_cache(), read_host_output));
    let mut cfgs: Option<Option<CfgSet>> = None;

    let mut tables: Vec<(Verdict, Vec<String>)> = names
        .iter()
        .map(|name| {
            let applies = predicate_of(name).map_or_else(
                || triple().map_or(Verdict::Unknown, |triple| Verdict::from(triple == name)),
                |predicate| {
                    cfgs.get_or_insert_with(|| probe_cfgs(target))
                        .as_ref()
                        .map_or(Verdict::Unknown, |cfgs| cfgs.decide_str(predicate))
                },
            );

            // The variable spelling of a key wins over every file that states it, as it does for
            // any cargo configuration value. Only a table named by a triple has one: the variable
            // form of a `cfg(…)` key is not a name cargo will construct.
            let flags = predicate_of(name)
                .is_none()
                .then(|| environment.target_flags(name).map(split))
                .flatten()
                .unwrap_or_else(|| config.strings(&["target", name, "rustflags"]));

            (applies, flags)
        })
        .collect();

    // A variable can also name a triple no file mentions at all. Only the triple in force is
    // reachable, because the variable's name is an uppercased, underscored spelling of the triple
    // and that mapping cannot be run backwards to recover the triples the environment names.
    if let Some(triple) = triple()
        && !names.iter().any(|name| name == triple)
        && let Some(flags) = environment.target_flags(triple)
    {
        tables.push((Verdict::Yes, split(flags)));
    }

    tables
}

/// The component a triple contributes to a `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` variable name.
///
/// Cargo's rule for spelling any configuration key as a variable: uppercase it, and replace `-` and
/// `.` with `_`.
fn variable_component(triple: &str) -> String {
    triple.to_uppercase().replace(
        // #[gamma::skip(collection.reverse_array, reason = "The character array is a pattern membership set; reversing its order leaves every match unchanged.", tag = "equivalent")]
        ['-', '.'],
        "_",
    )
}

/// The predicate inside a `cfg(…)` table name, or nothing for a table named by a triple.
fn predicate_of(table: &str) -> Option<&str> {
    table.strip_prefix("cfg(")?.strip_suffix(')')
}

/// The predicates that hold for a target, as the compiler's own answer about it.
///
/// Deliberately asked without the flags being resolved: they are what this is being asked in order
/// to choose. Failing to run says nothing, which leaves every `cfg(…)` table unread and its names
/// unanswerable — the same direction every other uncertainty in this module resolves in.
fn probe_cfgs(target: Option<&str>) -> Option<CfgSet> {
    probe_cfgs_using(target, |name| env::var(name), Command::output)
}

fn probe_cfgs_using(
    target: Option<&str>,
    get: impl FnOnce(&str) -> Result<String, env::VarError>,
    run: impl FnOnce(&mut Command) -> std::io::Result<std::process::Output>,
) -> Option<CfgSet> {
    let program = get("RUSTC").unwrap_or_else(|_absent| "rustc".to_owned());
    let mut command = Command::new(program);

    let _builder = command.arg("--print").arg("cfg");

    if let Some(triple) = target {
        let _builder = command.arg("--target").arg(triple);
    }

    let output = run(&mut command).ok().filter(|output| output.status.success())?;

    Some(CfgSet::parse(&String::from_utf8_lossy(&output.stdout)))
}

/// The predicate names a flag vector settles, whichever spelling it settles them in.
///
/// Read from a table this build does not use, so that each name can be marked unanswerable. The
/// `-C` options are here for the same reason the `--cfg` names are: [`assertions`] and [`codegen`]
/// read them out of the chosen vector, so a table that sets one and is not chosen leaves that
/// predicate to be answered by something describing a different compilation.
fn decided_names(flags: &[String]) -> Vec<String> {
    let mut names: Vec<String> = valued(flags, "--cfg").into_iter().map(|predicate| name_of(&predicate)).collect();

    for option in options(flags) {
        if option
            .strip_prefix("debug-assertions")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
        {
            names.push("debug_assertions".to_owned());
        } else if option.starts_with("panic=") {
            names.push("panic".to_owned());
        } else if option.starts_with("target-feature=") {
            names.push("target_feature".to_owned());
        }
    }

    names
}

/// Process-wide storage for the compiler's stable host-triple answer.
fn host_cache() -> &'static std::sync::OnceLock<Option<String>> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    &HOST
}

/// The compiler's own triple, asked for only when a target table might apply to it.
///
/// A `target.<triple>.rustflags` table is in force for a build with no `--target` when the triple
/// is the host's, so answering that needs the host's name — and nothing else here does, which is
/// why it is not asked for up front. `asked_about` is the caller's statement that something —
/// a configuration table or a `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` variable — names a triple at all.
fn host_triple<'a>(
    config: &CargoConfig,
    asked_about: bool,
    cache: &'a std::sync::OnceLock<Option<String>>,
    read_output: impl FnOnce() -> Option<String>,
) -> Option<&'a str> {
    if !asked_about && config.keys(&["target"]).is_empty() {
        return None;
    }

    cache.get_or_init(|| host_triple_using(config, asked_about, read_output)).as_deref()
}

// #[gamma::skip(fn_value.none, reason = "This thin native host-query adapter reads RUSTC and spawns rustc -vV; its exact behavior cannot be observed without forbidden process/environment dependencies. The output conversion and host policy are tested through owned runners.", tag = "native-boundary")]
fn read_host_output() -> Option<String> {
    let program = env::var(
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "This thin native host-query adapter reads RUSTC and spawns rustc -vV; its exact behavior cannot be observed without forbidden process/environment dependencies. The output conversion and host policy are tested through owned runners.", tag = "native-boundary")]
        "RUSTC",
    )
    .unwrap_or_else(|_absent|
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "This thin native host-query adapter reads RUSTC and spawns rustc -vV; its exact behavior cannot be observed without forbidden process/environment dependencies. The output conversion and host policy are tested through owned runners.", tag = "native-boundary")]
    "rustc".to_owned());

    // #[gamma::skip(call.replace_with_default, call_result.default, reason = "This thin native host-query adapter reads RUSTC and spawns rustc -vV; its exact behavior cannot be observed without forbidden process/environment dependencies. The output conversion and host policy are tested through owned runners.", tag = "native-boundary")]
    read_host_output_using(|| {
        Command::new(program)
            .arg(
                // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "This thin native host-query adapter reads RUSTC and spawns rustc -vV; its exact behavior cannot be observed without forbidden process/environment dependencies. The output conversion and host policy are tested through owned runners.", tag = "native-boundary")]
                "-vV",
            )
            .output()
    })
}

fn read_host_output_using(run: impl FnOnce() -> std::io::Result<std::process::Output>) -> Option<String> {
    let output = run().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn host_triple_using(config: &CargoConfig, asked_about: bool, read_output: impl FnOnce() -> Option<String>) -> Option<String> {
    if !asked_about && config.keys(&["target"]).is_empty() {
        return None;
    }

    read_output().and_then(|printed| parse_host(&printed))
}

#[cfg(test)]
fn host_from_output(run: impl FnOnce() -> std::io::Result<std::process::Output>) -> Option<String> {
    let output = run().ok()?;
    let printed = String::from_utf8_lossy(&output.stdout);
    parse_host(&printed)
}

fn parse_host(printed: &str) -> Option<String> {
    printed
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|triple| triple.trim().to_owned())
}

/// Splits a space-separated flag string, as cargo does for `RUSTFLAGS`.
fn split(flags: &str) -> Vec<String> {
    flags.split_whitespace().map(ToOwned::to_owned).collect()
}

/// Collects the values of a flag, written either as two arguments or joined by `=`.
///
/// The prefix has to be matched exactly before the `=`, or `--target-dir` would be read as a
/// target triple and every predicate would then describe a build that does not exist.
fn valued(args: &[String], flag: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut expecting = false;

    for argument in args {
        if expecting {
            found.push(argument.clone());
            expecting =
            // #[gamma::skip(assign_value.default, reason = "The assigned false is exactly the inferred primitive type's Default value.", tag = "equivalent")]
            false;

            continue;
        }

        if argument == flag {
            expecting = true;
        } else if let Some(value) = argument.strip_prefix(flag).and_then(|rest| rest.strip_prefix('=')) {
            found.push(value.to_owned());
        }
    }

    found
}

/// The name a `--cfg` value puts in force, without whatever it is set to.
fn name_of(predicate: &str) -> String {
    predicate.split_once('=').map_or(predicate, |(name, _value)| name).trim().to_owned()
}

/// The codegen options that decide a predicate, in the spelling `-C` takes.
///
/// `target-feature` decides the `target_feature` values and `panic` decides the `panic` one. The
/// profile's own `panic` setting is not consulted, because cargo ignores it for the `test` profile
/// — which is the profile gamma's `cargo test --no-run` build uses — and a flag is the only way it
/// can reach the compilation this describes.
fn codegen(flags: &[String]) -> Vec<String> {
    options(flags)
        .filter(|option| option.starts_with("target-feature=") || option.starts_with("panic="))
        .map(ToOwned::to_owned)
        .collect()
}

/// Whether the flags settle `debug_assertions` themselves.
///
/// `RUSTFLAGS` reaches rustc after the flags cargo derives from the profile, so a
/// `-C debug-assertions` there is the last word whatever the profile says.
fn assertions(flags: &[String]) -> Option<bool> {
    options(flags)
        .filter_map(|option| option.strip_prefix("debug-assertions"))
        .filter_map(|rest| match rest {
            // A bare `-C debug-assertions` turns them on.
            "" => Some(Some(true)),

            // Anything else that merely starts with the name — `-C debug-assertions-foo` — is a
            // different option, and must not be read as this one.
            _other => rest.strip_prefix('=').map(|value| match value.trim() {
                "y" | "yes" | "on" | "true" => Some(true),
                "n" | "no" | "off" | "false" => Some(false),
                _unrecognised => None,
            }),
        })
        .last()
        .flatten()
}

/// The `-C` options among a flag list, however they were spelled.
fn options(flags: &[String]) -> impl Iterator<Item = &str> {
    let mut expecting = false;

    flags.iter().filter_map(move |flag| {
        if expecting {
            expecting =
            // #[gamma::skip(assign_value.default, reason = "The assigned false is exactly the inferred primitive type's Default value.", tag = "equivalent")]
            false;

            return Some(flag.as_str());
        }

        if flag == "-C" || flag == "--codegen" {
            expecting = true;

            return None;
        }

        flag.strip_prefix("-C").or_else(|| flag.strip_prefix("--codegen="))
    })
}

/// The profile named on the command line, which outranks anything configured.
fn named_profile(extra: &[String]) -> Option<String> {
    if extra.iter().any(|argument| argument == "--release" || argument == "-r") {
        return Some("release".to_owned());
    }

    valued(extra, "--profile").pop()
}

/// Whether the profile the build will use has debug assertions on.
///
/// A run that names no profile builds with `cargo test`, which uses the `test` profile, so that is
/// what an unnamed profile resolves to rather than `dev`.
///
/// Returns `None` for a profile whose chain cannot be followed — a custom profile that inherits
/// from nothing, or from itself — because a guess either way deletes half of the conditionally
/// compiled code from the population.
fn profile_assertions_with_manifest(config: &CargoConfig, profile: Option<&str>, manifest: Option<&Table>) -> Option<bool> {
    let declared = |name: &str, key: &str| {
        config.string(&["profile", name, key]).map(ToOwned::to_owned).or_else(|| {
            manifest
                .and_then(|table| lookup(table, &["profile", name, key]))?
                .as_str()
                .map(ToOwned::to_owned)
        })
    };
    let switched = |name: &str| {
        ["debug-assertions", "debug_assertions"]
            .into_iter()
            .find_map(|key| lookup_bool(config, manifest, name, key))
    };

    let mut current = profile.unwrap_or("test").to_owned();

    for _hop in 0..PROFILE_DEPTH {
        if let Some(on) = switched(&current) {
            return Some(on);
        }

        // The two built-in profiles that settle the question outright. Both can be overridden,
        // which is why the declared value is consulted first.
        match current.as_str() {
            "dev" => return Some(true),
            "release" => return Some(false),
            _custom => {}
        }

        let parent = declared(&current, "inherits").or_else(|| match current.as_str() {
            "test" => Some("dev".to_owned()),
            "bench" => Some("release".to_owned()),
            _custom => None,
        })?;

        current = parent;
    }

    None
}

/// A profile's boolean setting, from the cargo configuration first and the manifest second.
fn lookup_bool(config: &CargoConfig, manifest: Option<&Table>, profile: &str, key: &str) -> Option<bool> {
    let path = ["profile", profile, key];

    config
        .tables
        .iter()
        .find_map(|(table, _origin)| lookup(table, &path)?.as_bool())
        .or_else(|| lookup(manifest?, &path)?.as_bool())
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::cell::Cell;
    use core::error::Error as _;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;

    use super::*;

    #[derive(Default)]
    struct Files(HashMap<Utf8PathBuf, Vec<u8>>);

    impl Files {
        fn read(&self, path: &Utf8Path) -> io::Result<Vec<u8>> {
            self.0.get(path).cloned().ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn reader(&self) -> impl Fn(&Utf8Path) -> io::Result<Vec<u8>> + '_ {
            |path| self.read(path)
        }

        fn write(&mut self, path: Utf8PathBuf, contents: &str) {
            let _previous = self.0.insert(path, contents.as_bytes().to_vec());
        }
    }

    #[test]
    fn oct29_empty_environment_restores_the_enclosing_scope_after_success_and_unwind() {
        for unwind in [false, true] {
            AMBIENT_ENVIRONMENT.with_borrow_mut(|slot| {
                assert!(slot.is_none());
                *slot = Some(Environment {
                    target: Some("enclosing-target".into()),
                    rustflags: Some("--cfg enclosing".into()),
                    ..Environment::default()
                });
            });
            let result = std::panic::catch_unwind(|| {
                with_empty_environment(|| {
                    let empty = Environment::ambient();
                    assert_eq!(empty.target, None);
                    assert_eq!(empty.rustflags, None);
                    assert!(!unwind, "exercise scoped environment restoration");
                });
            });
            assert_eq!(result.is_err(), unwind);
            let enclosing = Environment::ambient();
            assert_eq!(enclosing.target.as_deref(), Some("enclosing-target"));
            assert_eq!(enclosing.rustflags.as_deref(), Some("--cfg enclosing"));
            assert!(AMBIENT_ENVIRONMENT.with_borrow(Option::is_none));
        }
        with_empty_environment(|| {});
        assert!(AMBIENT_ENVIRONMENT.with_borrow(Option::is_none));
    }

    #[test]
    fn recovered_hyphenated_debug_assertions_take_precedence_over_the_legacy_alias() {
        for (preferred, legacy) in [(true, false), (false, true)] {
            let config = CargoConfig {
                tables: vec![(
                    format!("[profile.survivor]\ndebug-assertions = {preferred}\ndebug_assertions = {legacy}\n")
                        .parse()
                        .unwrap(),
                    "synthetic/.cargo/config.toml".into(),
                )],
                ..CargoConfig::default()
            };
            assert_eq!(profile_assertions_with_manifest(&config, Some("survivor"), None), Some(preferred));
        }
    }

    #[test]
    fn survivor_wrapper_lookup_is_forwarded_and_non_unicode_or_disappeared_target_flags_are_ignored() {
        let root = Utf8Path::new("synthetic/workspace");
        for preferred in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
            let chain = rustc_wrapper_chain_using(
                root,
                |name| (name == preferred).then(|| std::ffi::OsString::from("outer compiler wrapper")),
                &Environment::default(),
            );
            assert_eq!(chain, RustcWrapperChain::Interpose(Some("outer compiler wrapper".into())));
        }
        let environment = Environment::read(
            |name| {
                if name == "CARGO_TARGET_VALID_RUSTFLAGS" {
                    Ok("--cfg retained".to_owned())
                } else {
                    Err(env::VarError::NotPresent)
                }
            },
            [
                "CARGO_TARGET_MISSING_RUSTFLAGS".to_owned(),
                "CARGO_TARGET_VALID_RUSTFLAGS".to_owned(),
            ],
        );
        assert_eq!(environment.target_rustflags.len(), 1);
        assert_eq!(
            environment.target_rustflags.get("VALID").map(String::as_str),
            Some("--cfg retained")
        );
        assert!(!environment.target_rustflags.contains_key("MISSING"));
    }

    #[test]
    fn survivor_ambient_rustflags_leave_overridden_target_table_predicates_undecided() {
        let config = CargoConfig {
            tables: vec![(
                toml::from_str("[target.fixture-target]\nrustflags = ['--cfg', 'from_table', '-Cpanic=abort']\n")
                    .expect("valid Cargo configuration"),
                "synthetic/.cargo/config.toml".into(),
            )],
            ..CargoConfig::default()
        };
        for encoded in [false, true] {
            let environment = Environment {
                encoded_rustflags: encoded.then(String::new),
                rustflags: (!encoded).then(|| "--cfg from_environment".to_owned()),
                ..Environment::default()
            };
            let (flags, undecided) = rustflags(&environment, &config, Some("fixture-target"));
            assert_eq!(
                flags,
                if encoded {
                    Vec::<String>::new()
                } else {
                    vec!["--cfg".into(), "from_environment".into()]
                }
            );
            assert_eq!(undecided, ["from_table", "panic"]);
        }
        let (flags, undecided) = rustflags(&Environment::default(), &config, Some("fixture-target"));
        assert_eq!(flags, ["--cfg", "from_table", "-Cpanic=abort"]);
        assert_eq!(undecided.len(), 0);
    }

    #[test]
    fn survivor_cfg_and_host_probes_forward_rustc_and_return_native_process_failures() {
        let directory = crate::testing::workdir("cfg-probe-native-errors-");
        let missing = directory.path().join("missing-rustc");
        assert!(
            probe_cfgs_using(
                Some("fixture-target"),
                |name| {
                    assert_eq!(name, "RUSTC");
                    Ok(missing.to_string_lossy().into_owned())
                },
                |command| {
                    assert_eq!(command.get_program(), missing.as_os_str());
                    assert_eq!(
                        command.get_args().collect::<Vec<_>>(),
                        ["--print", "cfg", "--target", "fixture-target"]
                    );
                    command.output()
                }
            )
            .is_none()
        );
        assert!(
            probe_cfgs_using(
                None,
                |name| {
                    assert_eq!(name, "RUSTC");
                    Ok("rustc".to_owned())
                },
                std::process::Command::output
            )
            .is_some(),
            "the installed compiler answers about its host"
        );
        assert!(probe_cfgs_using(Some("not-a-real-rust-target"), |_| Ok("rustc".to_owned()), Command::output).is_none());
        assert!(host_from_output(|| Command::new(&missing).arg("-vV").output()).is_none());
        assert!(host_from_output(|| Command::new("rustc").arg("-vV").output()).is_some());
    }

    #[test]
    fn public_profile_and_requested_host_queries_use_explicit_inputs() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[build]\nrustflags = ['-Cdebug-assertions=off']\n\
             [profile.dev]\ndebug-assertions = true\n\
             [profile.quiet]\ninherits = 'dev'\ndebug-assertions = false\n",
        )]);
        // Empty RUSTFLAGS masks the fixture's configured flags to exercise profile resolution.
        let environment = Environment {
            rustflags: Some(String::new()),
            ..empty(&root)
        };
        assert_eq!(
            Build::resolve_in(&root, Some("quiet"), &[], &environment, &files.reader()).debug_assertions,
            Some(false)
        );
        assert_eq!(
            Build::resolve_in(&root, None, &[], &environment, &files.reader()).debug_assertions,
            Some(true)
        );

        let config = CargoConfig {
            tables: Vec::new(),
            ..CargoConfig::default()
        };
        let consulted = Cell::new(false);
        assert_eq!(
            host_triple_using(&config, false, || {
                consulted.set(true);
                Some("host: should-not-be-read\n".to_owned())
            }),
            None
        );
        assert!(!consulted.get(), "an unrequested host query must not consult the compiler");
        assert_eq!(
            host_triple_using(&config, true, || Some("rustc fixture\nhost: fixture-host\n".to_owned())),
            Some("fixture-host".to_owned()),
            "a named environment target needs the host even without file target tables"
        );
    }

    /// An in-memory tree, including only the explicitly supplied configuration and manifest files.
    fn tree(entries: &[(&str, &str)]) -> (Files, Utf8PathBuf) {
        let root = Utf8PathBuf::from("/users/fixture/workspace");
        let mut files = Files::default();
        for (path, contents) in entries {
            files.write(root.join(path), contents);
        }
        (files, root)
    }

    /// An environment holding nothing, so a fixture answers for itself.
    ///
    /// File reads are isolated separately, including the ancestor search above this Cargo home.
    fn empty(root: &Utf8Path) -> Environment {
        Environment {
            cargo_home: Some(root.join("nowhere")),
            ..Environment::default()
        }
    }

    #[test]
    fn git_metadata_cargo_environment_includes_workspace_ancestors_and_cargo_home() {
        let (mut files, root) = tree(&[
            (
                "member/.cargo/config.toml",
                "[env]\nGIT_INDEX_FILE = { value = 'source-index', force = true }\n",
            ),
            (".cargo/config", "[env]\nGIT_DIR = 'source-git'\n"),
            (".cargo/config.toml", "[env]\nIGNORED = 'legacy-config-wins'\n"),
            ("home/config.toml", "[env]\nGIT_CONFIG_COUNT = '1'\n"),
        ]);
        let environment = Environment {
            cargo_home: Some(root.join("home")),
            ..Environment::default()
        };
        files.write("/.cargo/config.toml".into(), "[env]\nKEEP = 'ancestor'\n");
        let variables = cargo_config_environment_in(
            CargoConfig::load(&root.join("member"), &environment, &|path| files.read(path)),
            &|path| files.read(path),
            &|_| panic!("configuration without includes needs no path identity"),
        )
        .unwrap();
        assert_eq!(
            variables,
            [
                ("GIT_INDEX_FILE".into(), root.join("member/.cargo/config.toml")),
                ("GIT_DIR".into(), root.join(".cargo/config")),
                ("KEEP".into(), "/.cargo/config.toml".into()),
                ("GIT_CONFIG_COUNT".into(), root.join("home/config.toml")),
            ]
        );
    }

    #[test]
    fn git_metadata_cargo_environment_checks_os_home_and_physical_ancestors() {
        let (files, root) = tree(&[
            ("os-home/.cargo/config.toml", "[env]\nGIT_INDEX_FILE = 'source-index'\n"),
            ("real/.cargo/config.toml", "[env]\nGIT_DIR = 'source-git'\n"),
        ]);
        let environment = Environment {
            cargo_home: Some(cargo_home_with(|_| None, || Ok(root.join("os-home").into_std_path_buf())).unwrap()),
            ..Environment::default()
        };
        let alias = root.join("alias/cache/workspace");
        let physical = root.join("real/leaf/cache/workspace");
        let variables = cargo_config_environment_at(&alias, &environment, &files.reader(), &|path| {
            assert_eq!(path, alias, "configuration without includes only resolves the working directory");
            Ok(physical.clone())
        })
        .unwrap();
        assert_eq!(
            variables,
            [
                ("GIT_DIR".into(), root.join("real/.cargo/config.toml")),
                ("GIT_INDEX_FILE".into(), root.join("os-home/.cargo/config.toml")),
            ]
        );
        let failure = cargo_home_with(|_| None, || Err(crate::error::error!("could not resolve Cargo's user home"))).unwrap_err();
        assert_eq!(failure.message(), "could not resolve Cargo's user home");
        assert!(failure.source().is_none());
        assert!(
            cargo_config_environment_at(&alias, &environment, &files.reader(), &|_| Err(crate::error::error!(
                "alias failure"
            )))
            .unwrap_err()
            .message()
            .contains("alias failure")
        );
        assert_eq!(
            cargo_home_with(
                |name| (name == "CARGO_HOME").then(|| root.join("explicit").into_std_path_buf().into_os_string()),
                || panic!("an explicit Cargo home does not need an OS lookup"),
            )
            .unwrap(),
            root.join("explicit")
        );
    }

    #[test]
    fn git_metadata_native_home_failure_preserves_platform_and_io_causes() {
        let failure = native_cargo_home_with(|| {
            Err(cargo_gamma_unsafe::PlatformError::because_static(
                cargo_gamma_unsafe::Situation::Refused,
                "native profile lookup failed",
                io::Error::new(io::ErrorKind::PermissionDenied, "fixture profile denied"),
            ))
        })
        .unwrap_err();
        assert_eq!(failure.message(), "could not resolve Cargo's user home");
        let platform = failure
            .source()
            .unwrap()
            .downcast_ref::<cargo_gamma_unsafe::PlatformError>()
            .unwrap();
        assert_eq!(platform.situation(), cargo_gamma_unsafe::Situation::Refused);
        assert_eq!(platform.to_string(), "native profile lookup failed");
        let cause = platform.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(cause.to_string(), "fixture profile denied");
    }

    #[test]
    fn git_metadata_cargo_home_overlay_checks_native_home_instead_of_parent_home() {
        let (files, root) = tree(&[
            ("parent/.cargo/config.toml", "[env]\nKEEP = 'parent'\n"),
            ("native/.cargo/config.toml", "[env]\nGIT_INDEX_FILE = 'source-index'\n"),
        ]);
        let parent = root.join("parent").into_std_path_buf().into_os_string();
        let native = root.join("native");
        #[cfg(windows)]
        let platform_home = "USERPROFILE";
        #[cfg(not(windows))]
        let platform_home = "HOME";
        for value in [None, Some(std::ffi::OsStr::new(""))] {
            let overrides = [
                (std::ffi::OsStr::new("CARGO_HOME"), value),
                (std::ffi::OsStr::new(platform_home), value),
            ];
            let environment = Environment {
                cargo_home: Some(cargo_home_for(overrides, |_| Some(parent.clone()), || Ok(native.clone().into_std_path_buf())).unwrap()),
                ..Environment::default()
            };
            let variables =
                cargo_config_environment_at(&root.join("workspace"), &environment, &files.reader(), &|path| Ok(path.to_owned())).unwrap();
            assert_eq!(variables, [("GIT_INDEX_FILE".into(), native.join(".cargo/config.toml"))]);
        }
    }

    #[test]
    #[cfg(feature = "system-tests")]
    fn git_metadata_native_home_matches_a_child_with_empty_home_variables() {
        const MODE: &str = "GAMMA_NATIVE_HOME_PROBE";
        const OUTPUT: &str = "GAMMA_NATIVE_HOME_OUTPUT";
        if let Some(mode) = env::var_os(MODE) {
            let path = if mode == "empty-child" {
                Utf8PathBuf::from_path_buf(env::home_dir().expect("native child has an OS user home"))
                    .unwrap()
                    .join(".cargo")
            } else {
                let overrides = [
                    (std::ffi::OsStr::new("CARGO_HOME"), Some(std::ffi::OsStr::new(""))),
                    (std::ffi::OsStr::new("HOME"), Some(std::ffi::OsStr::new(""))),
                    (std::ffi::OsStr::new("USERPROFILE"), Some(std::ffi::OsStr::new(""))),
                ];
                effective_cargo_home(overrides).unwrap()
            };
            fs::write(env::var_os(OUTPUT).unwrap(), path.as_str()).unwrap();
            return;
        }
        let directory = crate::testing::private_system_tempdir("git-home-overlay-");
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let custom = root.join("custom-parent");
        for mode in ["empty-child", "overlay"] {
            let value = if mode == "empty-child" { "" } else { custom.as_str() };
            let result = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cfg::build::tests::git_metadata_native_home_matches_a_child_with_empty_home_variables",
                    "--nocapture",
                ])
                .env(MODE, mode)
                .env(OUTPUT, root.join(mode))
                .env("CARGO_HOME", "")
                .env("HOME", value)
                .env("USERPROFILE", value)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let expected = fs::read_to_string(root.join("empty-child")).unwrap();
        assert_ne!(expected, custom.join(".cargo").as_str());
        assert_eq!(fs::read_to_string(root.join("overlay")).unwrap(), expected);
    }

    #[test]
    fn git_metadata_cargo_home_refuses_non_unicode_without_falling_back() {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(windows)]
        use std::os::windows::ffi::OsStringExt as _;
        #[cfg(windows)]
        let invalid = std::ffi::OsString::from_wide(&[0xd800]);
        #[cfg(unix)]
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        #[cfg(windows)]
        let platform_home = "USERPROFILE";
        #[cfg(not(windows))]
        let platform_home = "HOME";
        #[cfg(windows)]
        let keys = ["CARGO_HOME", platform_home, "cargo_home", "userprofile"];
        #[cfg(not(windows))]
        let keys = ["CARGO_HOME", platform_home];
        for key in keys {
            let overrides = [
                (std::ffi::OsStr::new("CARGO_HOME"), None),
                (std::ffi::OsStr::new(key), Some(invalid.as_os_str())),
            ];
            let failure = cargo_config_environment_for(Utf8Path::new("not-read"), overrides).unwrap_err();
            assert_eq!(
                failure.message(),
                "Cargo home is not UTF-8; select a UTF-8 CARGO_HOME before running cargo-gamma"
            );
            let cause = failure.source().unwrap().downcast_ref::<env::VarError>().unwrap();
            let env::VarError::NotUnicode(path) = cause else {
                panic!("non-Unicode home must retain its native path");
            };
            let expected = if key.eq_ignore_ascii_case("CARGO_HOME") {
                std::path::PathBuf::from(&invalid)
            } else {
                std::path::PathBuf::from(&invalid).join(".cargo")
            };
            assert_eq!(path, expected.as_os_str());
        }
        let (files, root) = tree(&[("explicit/config.toml", "[env]\nGIT_INDEX_FILE = 'source-index'\n")]);
        let explicit = root.join("explicit");
        let environment = Environment {
            cargo_home: Some(
                cargo_home_with(
                    |name| {
                        Some(if name == "CARGO_HOME" {
                            explicit.clone().into_std_path_buf().into_os_string()
                        } else {
                            invalid.clone()
                        })
                    },
                    || panic!("explicit Cargo home takes precedence"),
                )
                .unwrap(),
            ),
            ..Environment::default()
        };
        assert_eq!(
            cargo_config_environment_at(&root, &environment, &files.reader(), &|path| Ok(path.to_owned())).unwrap(),
            [("GIT_INDEX_FILE".into(), explicit.join("config.toml"))]
        );
    }

    #[test]
    fn git_metadata_cargo_environment_uses_platform_home_and_explicit_override() {
        let (files, root) = tree(&[
            ("home/.cargo/config.toml", "[env]\nGIT_CONFIG = 'home-config'\n"),
            ("profile/.cargo/config.toml", "[env]\nGIT_INDEX_FILE = 'source-index'\n"),
            ("explicit/config.toml", "[env]\nKEEP = 'explicit-home'\n"),
        ]);
        let explicit_home = root.join("explicit");
        for cargo_home in [None, Some(""), Some(explicit_home.as_str())] {
            let environment = Environment {
                cargo_home: Some(
                    cargo_home_with(
                        |name| match name {
                            "CARGO_HOME" => cargo_home.map(Into::into),
                            "HOME" => Some(root.join("home").into_std_path_buf().into_os_string()),
                            "USERPROFILE" => Some(root.join("profile").into_std_path_buf().into_os_string()),
                            _ => panic!("unexpected home variable: {name}"),
                        },
                        || panic!("explicit platform home needs no OS lookup"),
                    )
                    .unwrap(),
                ),
                ..Environment::default()
            };
            let variables = cargo_config_environment_in(
                CargoConfig::load(&root.join("workspace"), &environment, &files.reader()),
                &files.reader(),
                &|_| panic!("configuration without includes needs no path identity"),
            )
            .unwrap();
            let (name, path) = if cargo_home == Some(explicit_home.as_str()) {
                ("KEEP", "explicit/config.toml")
            } else if cfg!(windows) {
                ("GIT_INDEX_FILE", "profile/.cargo/config.toml")
            } else {
                ("GIT_CONFIG", "home/.cargo/config.toml")
            };
            assert_eq!(variables, [(name.to_owned(), root.join(path))]);
        }
    }

    #[test]
    fn git_metadata_cargo_environment_resolves_relative_home_from_child_directory() {
        let (files, root) = tree(&[
            ("cargo-home/config.toml", "[env]\nKEEP = 'caller-config'\n"),
            ("child/cargo-home/config.toml", "[env]\nGIT_INDEX_FILE = 'source-index'\n"),
        ]);
        let environment = Environment::read(
            |name| {
                if name == "CARGO_HOME" {
                    Ok("cargo-home".to_owned())
                } else {
                    Err(env::VarError::NotPresent)
                }
            },
            [],
        );
        let variables = cargo_config_environment_in(
            CargoConfig::load(&root.join("child"), &environment, &files.reader()),
            &files.reader(),
            &|_| panic!("configuration without includes needs no path identity"),
        )
        .unwrap();
        assert_eq!(
            variables,
            [("GIT_INDEX_FILE".into(), root.join("child/cargo-home/config.toml"))],
            "the scan must see the home Cargo loads from its child directory, not the caller"
        );
    }

    #[test]
    fn git_metadata_cargo_environment_checks_included_inputs_and_stops_cycles() {
        let (_, root) = tree(&[]);
        let origin = root.join("config.toml");
        let included = root.join("included.toml");
        let alias = root.join("alias.toml");
        let load = |text: &str, bytes: Option<&[u8]>| {
            let files = Files(
                bytes
                    .into_iter()
                    .flat_map(|bytes| [(included.clone(), bytes.to_vec()), (alias.clone(), bytes.to_vec())])
                    .collect(),
            );
            let reads = std::cell::Cell::new(0);
            cargo_config_environment_in(
                CargoConfig {
                    tables: vec![(toml::from_str(text).unwrap(), origin.clone())],
                    ..CargoConfig::default()
                },
                &|path| {
                    reads.set(reads.get() + 1);
                    if reads.get() > 4 {
                        return Err(io::Error::other(
                            "include traversal did not terminate within the supplied read budget",
                        ));
                    }
                    files.read(path)
                },
                &|path| {
                    assert!(path == included || path == alias, "unexpected identity lookup: {path}");
                    Ok(included.clone())
                },
            )
        };
        let failure = load("include = ['included.toml']", None).unwrap_err();
        assert_eq!(
            failure.message(),
            format!("could not read included Cargo configuration `{included}`")
        );
        let cause = failure.source().unwrap().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::NotFound);
        let failure = load("include = ['included.toml']", Some(&[0xff])).unwrap_err();
        assert_eq!(failure.message(), format!("included Cargo configuration `{included}` is not UTF-8"));
        let cause = failure.source().unwrap().downcast_ref::<std::str::Utf8Error>().unwrap();
        assert_eq!(cause.valid_up_to(), 0);
        assert_eq!(cause.error_len(), Some(1));
        let failure = load("include = ['included.toml']", Some(b"invalid [toml")).unwrap_err();
        assert_eq!(
            failure.message(),
            format!("could not parse included Cargo configuration `{included}`")
        );
        let cause = failure.source().unwrap().downcast_ref::<toml::de::Error>().unwrap();
        assert_eq!(cause.message(), "key with no value, expected `=`");
        assert_eq!(cause.span(), Some(8..8));
        assert_eq!(
            load(
                "include = [{ path = 'missing.toml', optional = true }, { path = 'included.toml' }]",
                Some(b"include = ['alias.toml']\n[env]\nGIT_CONFIG = 'source-config'\n")
            )
            .unwrap(),
            [("GIT_CONFIG".into(), included)]
        );
    }

    #[test]
    fn git_metadata_cargo_environment_checks_later_includes_after_unknown_and_repeated_entries() {
        let (files, root) = tree(&[
            ("first.toml", "[env]\nKEEP = 'version-input'\n"),
            ("last.toml", "[env]\nGIT_INDEX_FILE = 'source-index'\n"),
        ]);
        let config = CargoConfig {
            tables: vec![(
                toml::from_str("include = [false, 'first.toml', 'first.toml', 'last.toml']").unwrap(),
                root.join("config.toml"),
            )],
            ..CargoConfig::default()
        };
        let variables = cargo_config_environment_in(config, &files.reader(), &|path| Ok(path.to_owned())).unwrap();
        assert_eq!(
            variables,
            [
                ("KEEP".into(), root.join("first.toml")),
                ("GIT_INDEX_FILE".into(), root.join("last.toml")),
            ],
            "an unrecognized or already visited entry must not hide a later storage override"
        );
    }

    #[test]
    fn git_metadata_cargo_environment_propagates_optional_read_and_identity_failures() {
        let (_, root) = tree(&[]);
        let included = root.join("included.toml");
        for fail_read in [true, false] {
            let config = CargoConfig {
                tables: vec![(
                    toml::from_str("include = [{ path = 'included.toml', optional = true }]").unwrap(),
                    root.join("config.toml"),
                )],
                ..CargoConfig::default()
            };
            let failure = cargo_config_environment_in(
                config,
                &|path| {
                    assert_eq!(path, included);
                    if fail_read {
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "fixture read denial"))
                    } else {
                        Ok(b"[env]\nGIT_DIR = 'source-git'\n".to_vec())
                    }
                },
                &|path| {
                    assert!(!fail_read, "a failed read must not resolve identity");
                    assert_eq!(path, included);
                    Err(crate::error::error!("fixture identity failure"))
                },
            )
            .expect_err("optional includes may ignore absence, not read or identity failures");
            if fail_read {
                assert_eq!(
                    failure.message(),
                    format!("could not read included Cargo configuration `{included}`")
                );
                let cause = failure.source().unwrap().downcast_ref::<io::Error>().unwrap();
                assert_eq!(cause.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(cause.to_string(), "fixture read denial");
            } else {
                assert_eq!(failure.message(), "fixture identity failure");
                assert!(failure.source().is_none());
            }
        }
    }

    #[test]
    fn survivor_nested_lookup_and_explicit_codegen_predicate_names_do_not_guess_missing_values() {
        let table: Table = toml::from_str("[build]\ntarget = 'host'\n").unwrap();
        assert!(lookup(&table, &[]).is_none());
        assert!(lookup(&table, &["missing", "target"]).is_none());
        assert!(lookup(&table, &["build", "target", "nested"]).is_none());
        assert_eq!(lookup(&table, &["build", "target"]).and_then(Value::as_str), Some("host"));
        let flags = [
            "--cfg",
            "custom=\"yes\"",
            "-C",
            "debug-assertions",
            "-Cpanic=abort",
            "-Ctarget-feature=+sse2",
            "-Cdebug-assertions-extra=on",
            "-Copt-level=3",
        ]
        .map(str::to_owned);
        assert_eq!(decided_names(&flags), ["custom", "debug_assertions", "panic", "target_feature"]);
        let environment = Environment::read(|_| Err(env::VarError::NotPresent), ["CARGO_TARGET_GHOST_RUSTFLAGS".to_owned()]);
        assert!(environment.target_rustflags.is_empty());
    }

    #[test]
    fn git_metadata_environment_names_and_home_fallbacks_are_read_exactly() {
        let values = std::collections::HashMap::from([
            ("HOME", "home"),
            ("USERPROFILE", "profile"),
            ("CARGO_BUILD_TARGET", "target"),
            ("CARGO_ENCODED_RUSTFLAGS", "encoded"),
            ("RUSTFLAGS", "plain"),
            ("CARGO_BUILD_RUSTFLAGS", "build"),
        ]);
        let mut asked = Vec::new();
        let environment = Environment::read(
            |name| {
                asked.push(name.to_owned());
                values.get(name).map(|value| (*value).to_owned()).ok_or(env::VarError::NotPresent)
            },
            [],
        );

        assert_eq!(
            asked,
            [
                "CARGO_HOME",
                if cfg!(windows) { "USERPROFILE" } else { "HOME" },
                "CARGO_BUILD_TARGET",
                "CARGO_ENCODED_RUSTFLAGS",
                "RUSTFLAGS",
                "CARGO_BUILD_RUSTFLAGS",
            ]
        );
        assert_eq!(
            environment.cargo_home.as_deref(),
            Some(Utf8Path::new(if cfg!(windows) { "profile/.cargo" } else { "home/.cargo" }))
        );
        assert_eq!(environment.target.as_deref(), Some("target"));
        assert_eq!(environment.encoded_rustflags.as_deref(), Some("encoded"));
        assert_eq!(environment.rustflags.as_deref(), Some("plain"));
        assert_eq!(environment.build_rustflags.as_deref(), Some("build"));

        let profile = Environment::read(
            |name| {
                (name == "USERPROFILE")
                    .then(|| "profile".to_owned())
                    .ok_or(env::VarError::NotPresent)
            },
            [],
        );
        assert_eq!(
            profile.cargo_home.as_deref(),
            cfg!(windows).then_some(Utf8Path::new("profile/.cargo"))
        );
    }

    fn resolve(files: &Files, root: &Utf8Path, profile: Option<&str>, extra: &[&str]) -> Build {
        let extra: Vec<String> = extra.iter().map(|argument| (*argument).to_owned()).collect();

        Build::resolve_in(root, profile, &extra, &empty(root), &files.reader())
    }

    /// The settings a record has to notice are read whole, not through the resolution that
    /// collapses them: a target table this build does not read still decides what a build that does
    /// read it compiles.
    #[test]
    fn the_settings_name_every_file_borne_input_the_resolution_reads() {
        let (files, root) = tree(&[
            (
                ".cargo/config.toml",
                "[build]\ntarget = \"wasm32-unknown-unknown\"\nrustflags = [\"--cfg\", \"loom\"]\n\n[target.'cfg(unix)']\nrustflags = [\"-Cdebug-assertions=on\"]\n\n[profile.dev]\ndebug-assertions = false\n",
            ),
            ("Cargo.toml", "[profile.mutants]\ninherits = \"release\"\ndebug-assertions = true\n"),
        ]);

        let settings = Build::settings_in(&root, &empty(&root), &files.reader());

        assert!(settings.contains(&"build.target=wasm32-unknown-unknown".to_owned()), "{settings:?}");
        assert!(settings.contains(&"build.rustflags=--cfg".to_owned()), "{settings:?}");
        assert!(settings.contains(&"build.rustflags=loom".to_owned()), "{settings:?}");
        assert!(
            settings.contains(&"target.cfg(unix).rustflags=-Cdebug-assertions=on".to_owned()),
            "{settings:?}"
        );
        assert_eq!(
            settings.iter().filter(|part| part.starts_with("profile=")).count(),
            2,
            "both the configuration's profiles and the manifest's are read: {settings:?}"
        );
    }

    /// A workspace nobody has configured says nothing, rather than saying something that varies
    /// with the machine the tests run on.
    #[test]
    fn an_unconfigured_workspace_holds_no_settings() {
        let (files, root) = tree(&[]);

        assert_eq!(Build::settings_in(&root, &empty(&root), &files.reader()).len(), 0);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn ambient_rustc_wrappers_are_preserved_with_rustc_wrapper_taking_precedence() {
        let rustc = environment_wrapper(|name| match name {
            "RUSTC_WRAPPER" => Some(std::ffi::OsString::from("rustc-wrapper")),
            "CARGO_BUILD_RUSTC_WRAPPER" => Some(std::ffi::OsString::from("cargo-wrapper")),
            _other => None,
        });
        let cargo = environment_wrapper(|name| match name {
            "CARGO_BUILD_RUSTC_WRAPPER" => Some(std::ffi::OsString::from("cargo-wrapper")),
            _other => None,
        });

        assert_eq!(rustc, Some(std::ffi::OsString::from("rustc-wrapper")));
        assert_eq!(cargo, Some(std::ffi::OsString::from("cargo-wrapper")));
    }

    #[test]
    fn an_ambient_wrapper_is_interposed_without_consulting_cargo_configuration() {
        let outer = std::ffi::OsString::from("ambient");

        assert_eq!(
            configured_wrapper_chain(Some(outer.clone()), || panic!("an ambient wrapper bypasses configuration")),
            RustcWrapperChain::Interpose(Some(outer))
        );
    }

    #[test]
    fn configured_outer_wrappers_are_resolved_without_replacing_cargos_workspace_wrapper() {
        for value in ["wrapper", "tools/wrapper", ""] {
            let text = format!("[build]\nrustc-wrapper = {value:?}\nrustc-workspace-wrapper = 'tools/workspace-wrapper'\n");
            let root = Utf8Path::new("wrapper-inputs");
            let expected = match value {
                "" => None,
                "wrapper" => Some("wrapper".into()),
                _ => Some(root.join(value).into_std_path_buf().into_os_string()),
            };
            assert_eq!(
                configured_wrapper_chain(None, || vec![(toml::from_str(&text).unwrap(), root.join(".cargo/config.toml"),)]),
                RustcWrapperChain::Interpose(expected)
            );
        }

        for key in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
            let text = format!(
                "[build]\nrustc-workspace-wrapper = 'tools/workspace-wrapper'\n[env]\n{key} = {{ value = 'child-only-wrapper', force = true }}\n"
            );
            assert_eq!(
                configured_wrapper_chain(None, || vec![(
                    toml::from_str(&text).unwrap(),
                    "wrapper-inputs/.cargo/config.toml".into(),
                )]),
                RustcWrapperChain::Interpose(None),
                "[env].{key} changes child environment, not Cargo's selected wrapper"
            );
        }
    }

    #[test]
    fn relative_wrapper_paths_require_a_declaring_config_directory() {
        assert_eq!(
            configured_wrapper_chain(None, || vec![(
                toml::from_str("[build]\nrustc-wrapper = 'tools/wrapper'").unwrap(),
                "config.toml".into(),
            )]),
            RustcWrapperChain::StandDown
        );
    }

    #[test]
    fn string_lists_ignore_nonstring_values_without_manufacturing_configuration() {
        let config = CargoConfig {
            tables: vec![(
                toml::from_str("[build]\ntarget = 42\nrustflags = ['--cfg', 7, 'custom']").unwrap(),
                "config.toml".into(),
            )],
            ..CargoConfig::default()
        };
        assert_eq!(config.strings(&["build", "target"]), Vec::<String>::new());
        assert_eq!(config.strings(&["build", "rustflags"]), ["--cfg", "custom"]);
    }

    #[test]
    fn nov21_backslash_wrapper_paths_are_relative_to_the_declaring_configuration() {
        let root = Utf8Path::new("wrapper-inputs");
        assert_eq!(
            configured_wrapper_chain(None, || vec![(
                toml::from_str("[build]\nrustc-wrapper = 'tools\\outer-wrapper'\n").unwrap(),
                root.join(".cargo/config.toml"),
            )]),
            RustcWrapperChain::Interpose(Some(root.join(r"tools\outer-wrapper").into_std_path_buf().into_os_string()))
        );
    }

    #[test]
    fn configured_wrappers_keep_the_declaring_directory_and_empty_environment_disables_them() {
        let root = Utf8Path::new("wrapper-inputs");
        let mut tables = [
            (
                "workspace/.cargo/config.toml",
                "[build]\nrustc-workspace-wrapper = 'member-wrapper'\n",
            ),
            (".cargo/config.toml", "[build]\nrustc-wrapper = 'ancestor/outer-wrapper'\n"),
            ("home/config.toml", "[build]\nrustc-wrapper = 'bin/home-wrapper'\n"),
        ]
        .map(|(origin, contents)| (toml::from_str(contents).unwrap(), root.join(origin)))
        .to_vec();
        assert_eq!(
            configured_wrapper_chain(None, || tables.clone()),
            RustcWrapperChain::Interpose(Some(root.join("ancestor/outer-wrapper").into_std_path_buf().into_os_string()))
        );
        assert_eq!(
            configured_wrapper_chain(
                environment_wrapper(|name| match name {
                    "RUSTC_WRAPPER" => Some("".into()),
                    "CARGO_BUILD_RUSTC_WRAPPER" => Some("ignored".into()),
                    _ => None,
                }),
                || panic!("an empty environment override must bypass configuration"),
            ),
            RustcWrapperChain::Interpose(None)
        );
        let _ancestor = tables.remove(1);
        assert_eq!(
            configured_wrapper_chain(None, || tables),
            RustcWrapperChain::Interpose(Some(root.join("bin/home-wrapper").into_std_path_buf().into_os_string()))
        );
    }

    #[test]
    fn malformed_wrapper_configuration_is_left_for_cargo_to_reject() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\nrustc-wrapper = true\n")]);
        assert_eq!(
            rustc_wrapper_chain_in(&root, None, &empty(&root), &files.reader()),
            RustcWrapperChain::StandDown
        );
    }

    #[test]
    fn no_wrapper_configuration_allows_direct_interposition() {
        let (files, root) = tree(&[]);

        assert_eq!(
            rustc_wrapper_chain_in(&root, None, &empty(&root), &files.reader()),
            RustcWrapperChain::Interpose(None)
        );
    }

    #[test]
    fn an_unprojected_cargo_setting_still_moves_the_record_input() {
        let (mut files, root) = tree(&[(".cargo/config.toml", "[env]\nSUBJECT_MODE = \"one\"\n")]);
        let before = Build::settings_in(&root, &empty(&root), &files.reader());

        files.write(root.join(".cargo/config.toml"), "[env]\nSUBJECT_MODE = \"two\"\n");

        assert_ne!(before, Build::settings_in(&root, &empty(&root), &files.reader()));
    }

    #[test]
    fn a_user_cargo_setting_still_moves_the_record_input() {
        let (mut files, root) = tree(&[("home/config.toml", "[env]\nSUBJECT_MODE = \"one\"\n")]);
        let home = root.join("home");
        let environment = Environment {
            cargo_home: Some(home.clone()),
            ..Environment::default()
        };
        let before = Build::settings_in(&root, &environment, &files.reader());

        files.write(home.join("config.toml"), "[env]\nSUBJECT_MODE = \"two\"\n");

        assert_ne!(before, Build::settings_in(&root, &environment, &files.reader()));
    }

    /// The record keys on the target before it has a workspace, so this answers from the two
    /// sources that do not need one — and from neither of them when they disagree with each other,
    /// which is a build no single set of predicates describes.
    #[test]
    fn the_requested_targets_are_the_ones_the_command_line_and_the_environment_ask_for() {
        let extra = ["--target=wasm32-unknown-unknown".to_owned()];
        let both = [
            "--target=wasm32-unknown-unknown".to_owned(),
            "--target".to_owned(),
            "aarch64-apple-darwin".to_owned(),
        ];

        assert_eq!(Build::requested_targets(&[], None), Vec::<String>::new());
        assert_eq!(
            Build::requested_targets(&[], Some("x86_64-unknown-linux-musl")),
            ["x86_64-unknown-linux-musl"]
        );
        assert_eq!(
            Build::requested_targets(&extra, Some("x86_64-unknown-linux-musl")),
            ["wasm32-unknown-unknown"],
            "a passthrough target outranks the variable, as it does for cargo"
        );
        assert_eq!(
            Build::requested_targets(&both, None),
            ["aarch64-apple-darwin", "wasm32-unknown-unknown"]
        );
    }

    #[test]
    fn requested_targets_are_deduplicated_even_when_repeated_out_of_order() {
        let args = ["--target", "b", "--target", "a", "--target", "b"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();

        assert_eq!(Build::requested_targets(&args, Some("ignored")), ["a", "b"]);
        assert_eq!(target(&args, &Environment::default(), &CargoConfig::default()), (None, true));
    }

    #[test]
    fn duplicate_configured_targets_still_describe_one_build() {
        let table = toml::from_str("[build]\ntarget = [\"x86_64-pc-windows-msvc\", \"x86_64-pc-windows-msvc\"]\n").unwrap();
        let config = CargoConfig {
            tables: vec![(table, "synthetic/.cargo/config.toml".into())],
            ..CargoConfig::default()
        };

        assert_eq!(
            target(&[], &Environment::default(), &config),
            (Some("x86_64-pc-windows-msvc".to_owned()), false)
        );
    }

    #[test]
    fn a_passthrough_target_is_read_however_it_is_written() {
        let (files, root) = tree(&[]);

        assert_eq!(
            resolve(&files, &root, None, &["--target", "wasm32-unknown-unknown"])
                .target
                .as_deref(),
            Some("wasm32-unknown-unknown")
        );
        assert_eq!(
            resolve(&files, &root, None, &["--target=wasm32-unknown-unknown"]).target.as_deref(),
            Some("wasm32-unknown-unknown")
        );
    }

    /// `--target-dir` shares the first eight characters with `--target` and says nothing about the
    /// triple. Reading it as one would describe a build that does not exist.
    #[test]
    fn a_target_directory_is_not_a_target() {
        let (files, root) = tree(&[]);
        let build = resolve(&files, &root, None, &["--target-dir=elsewhere"]);

        assert_eq!(build.target, None);
        assert!(!build.several_targets);
    }

    #[test]
    fn resolution_reads_the_workspace_configuration() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\ntarget=\"configured-publicly\"\n")]);

        assert_eq!(resolve(&files, &root, None, &[]).target.as_deref(), Some("configured-publicly"));
    }

    #[test]
    fn the_cargo_configuration_supplies_the_target() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\ntarget = \"aarch64-apple-darwin\"\n")]);

        assert_eq!(resolve(&files, &root, None, &[]).target.as_deref(), Some("aarch64-apple-darwin"));
    }

    /// A configured target is what the build uses only until something more specific says
    /// otherwise, which is the same order cargo itself applies.
    #[test]
    fn a_passthrough_target_outranks_the_configured_one() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\ntarget = \"aarch64-apple-darwin\"\n")]);

        assert_eq!(
            resolve(&files, &root, None, &["--target", "wasm32-unknown-unknown"])
                .target
                .as_deref(),
            Some("wasm32-unknown-unknown")
        );
    }

    /// A configuration file above the workspace still applies, because cargo reads every one of
    /// them on the way up.
    #[test]
    fn a_configuration_file_above_the_workspace_is_read() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\ntarget = \"aarch64-apple-darwin\"\n")]);
        let inner = root.join("member");

        assert_eq!(
            Build::resolve_in(&inner, None, &[], &empty(&root), &files.reader())
                .target
                .as_deref(),
            Some("aarch64-apple-darwin")
        );
    }

    #[test]
    fn configuration_search_obeys_cargo_precedence_and_reads_every_level() {
        let (files, root) = tree(&[
            (
                ".cargo/config.toml",
                "[build]\ntarget = \"near\"\nrustflags = [\"--cfg\", \"near\"]\n",
            ),
            (
                ".cargo/config",
                "[build]\ntarget = \"legacy-near\"\nrustflags = [\"--cfg\", \"legacy-near\"]\n",
            ),
            ("member/.cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"member\"]\n"),
            ("member/.cargo/config", "[build]\nrustflags = [\"--cfg\", \"legacy-member\"]\n"),
        ]);
        let config = CargoConfig::load(&root.join("member"), &empty(&root), &files.reader());

        assert_eq!(config.string(&["build", "target"]), Some("legacy-near"));
        assert_eq!(
            config.strings(&["build", "rustflags"]),
            vec!["--cfg", "legacy-member", "--cfg", "legacy-near"]
        );
    }

    #[test]
    fn isolated_reads_preserve_root_ancestors_and_a_separate_cargo_home() {
        let (mut files, root) = tree(&[
            (".cargo/config.toml", "[build]\nrustflags=['near']\n"),
            ("home/config.toml", "[build]\nrustflags=['global']\n"),
        ]);
        files.write("/.cargo/config.toml".into(), "[build]\nrustflags=['ancestor']\n");
        let environment = Environment {
            cargo_home: Some(root.join("home")),
            ..Environment::default()
        };

        let config = CargoConfig::load(&root, &environment, &files.reader());

        assert_eq!(config.strings(&["build", "rustflags"]), ["near", "ancestor", "global"]);
        assert_eq!(config.sources.len(), 3);
    }

    #[test]
    fn legacy_configuration_names_are_used_when_toml_is_absent() {
        let (files, root) = tree(&[
            ("workspace/.cargo/config", "[build]\ntarget=\"legacy-workspace\"\n"),
            ("home/config", "[build]\nrustflags=[\"legacy-home\"]\n"),
        ]);
        let workspace = root.join("workspace");
        let environment = Environment {
            cargo_home: Some(root.join("home")),
            ..Environment::default()
        };
        let config = CargoConfig::load(&workspace, &environment, &files.reader());

        assert_eq!(config.string(&["build", "target"]), Some("legacy-workspace"));
        assert_eq!(config.strings(&["build", "rustflags"]), vec!["legacy-home"]);
    }

    #[test]
    fn user_configuration_is_read_only_when_it_is_outside_the_workspace() {
        let (files, root) = tree(&[
            ("workspace/.cargo/config.toml", "[build]\nrustflags = [\"workspace\"]\n"),
            ("home/config.toml", "[build]\nrustflags = [\"home\"]\n"),
            ("home/config", "[build]\nrustflags = [\"legacy-home\"]\n"),
        ]);
        let workspace = root.join("workspace");
        let outside = Environment {
            cargo_home: Some(root.join("home")),
            ..Environment::default()
        };
        let inside = Environment {
            cargo_home: Some(workspace.join(".cargo")),
            ..Environment::default()
        };

        assert_eq!(
            CargoConfig::load(&workspace, &outside, &files.reader()).strings(&["build", "rustflags"]),
            vec!["workspace", "legacy-home"]
        );
        assert_eq!(
            CargoConfig::load(&workspace, &inside, &files.reader()).strings(&["build", "rustflags"]),
            vec!["workspace"]
        );
    }

    #[test]
    fn descendant_non_dot_cargo_home_reaches_resolution_and_record_settings_once() {
        let (files, root) = tree(&[("cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"from_descendant_home\"]\n")]);
        let environment = Environment {
            cargo_home: Some(root.join("cargo")),
            ..Environment::default()
        };

        let build = Build::resolve_in(&root, None, &[], &environment, &files.reader());
        let settings = Build::settings_in(&root, &environment, &files.reader());

        assert_eq!(build.cfgs, ["from_descendant_home"]);
        assert_eq!(
            settings.iter().filter(|part| part.starts_with("cargo-config:")).count(),
            1,
            "the configuration digest must contain the descendant home exactly once: {settings:?}"
        );
        assert!(
            settings.contains(&"build.rustflags=from_descendant_home".to_owned()),
            "{settings:?}"
        );
    }

    #[test]
    fn a_deeply_nested_cargo_cfg_key_is_left_undecided_before_parsing() {
        let predicate = format!("{}unix{}", "all(".repeat(100), ")".repeat(100));
        let config = format!("[target.'cfg({predicate})']\nrustflags = [\"--cfg\", \"deep_guard\"]\n");
        let (files, root) = tree(&[(".cargo/config.toml", &config)]);
        let build = resolve(&files, &root, None, &[]);

        assert_eq!(build.cfgs, Vec::<String>::new());
        assert_eq!(build.undecided, ["deep_guard"]);
    }

    #[test]
    fn table_keys_are_sorted_and_deduplicated() {
        let (files, root) = tree(&[
            (".cargo/config.toml", "[target.z]\nrustflags=[]\n[target.a]\nrustflags=[]\n"),
            ("member/.cargo/config.toml", "[target.z]\nrustflags=[]\n[target.m]\nrustflags=[]\n"),
        ]);
        let config = CargoConfig::load(&root.join("member"), &empty(&root), &files.reader());

        assert_eq!(config.keys(&["target"]), vec!["a", "m", "z"]);
        assert_eq!(config.keys(&["missing"]).len(), 0);
    }

    #[test]
    fn an_absent_configuration_is_not_recorded_as_an_unreadable_one() {
        let (files, root) = tree(&[]);
        let mut config = CargoConfig::default();

        assert!(!config.include(&root.join("missing.toml"), &files.reader()));
        assert_eq!(config.sources.len(), 0);
        assert_eq!(config.tables.len(), 0);
    }

    #[test]
    fn an_unreadable_configuration_is_recorded_as_an_input() {
        let root = Utf8Path::new("/users/fixture/workspace/.cargo/config.toml");
        let mut config = CargoConfig::default();

        assert!(config.include(root, &|path| {
            assert_eq!(path, root);
            Err(io::ErrorKind::PermissionDenied.into())
        }));
        assert_eq!(config.sources.len(), 1);
        assert!(config.sources[0].contains("unreadable"), "{}", config.sources[0]);
        assert_eq!(config.tables.len(), 0);
    }

    #[test]
    fn cargo_home_is_recognized_only_below_its_actual_parent() {
        assert!(cargo_home_was_walked(
            Utf8Path::new("/users/alice/work/tree"),
            Utf8Path::new("/users/alice/.cargo")
        ));
        assert!(!cargo_home_was_walked(
            Utf8Path::new("/other/alice/work/tree"),
            Utf8Path::new("/users/alice/.cargo")
        ));
        assert!(!cargo_home_was_walked(
            Utf8Path::new("/users/alice/work/tree"),
            Utf8Path::new("/users/alice/cargo")
        ));
    }

    /// No single set of predicates describes two targets, so a build of both is not evaluated at
    /// all rather than evaluated as whichever was written first.
    #[test]
    fn several_targets_are_reported_rather_than_picked_between() {
        let (files, root) = tree(&[]);
        let build = resolve(
            &files,
            &root,
            None,
            &["--target", "wasm32-unknown-unknown", "--target", "aarch64-apple-darwin"],
        );

        assert!(build.several_targets);
        assert_eq!(build.target, None);

        // The same triple twice is still one target.
        let repeated = resolve(
            &files,
            &root,
            None,
            &["--target", "wasm32-unknown-unknown", "--target", "wasm32-unknown-unknown"],
        );

        assert!(!repeated.several_targets);
        assert_eq!(repeated.target.as_deref(), Some("wasm32-unknown-unknown"));
    }

    #[test]
    fn target_sources_fall_back_in_order_and_are_normalised() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\ntarget = [\"z\", \"a\", \"z\"]\n")]);
        let config = CargoConfig::load(&root, &empty(&root), &files.reader());
        let environment = Environment {
            target: Some("environment".to_owned()),
            ..empty(&root)
        };

        assert_eq!(target(&[], &environment, &config), (Some("environment".to_owned()), false));
        assert_eq!(target(&[], &empty(&root), &config), (None, true));
    }

    #[test]
    fn configured_rustflags_carry_their_custom_predicates() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[build]\nrustflags = [\"--cfg\", \"loom\", \"-C\", \"target-feature=+avx2\", \"-C\", \"panic=abort\", \"-C\", \"opt-level=3\"]\n",
        )]);
        let build = resolve(&files, &root, None, &[]);

        assert_eq!(build.cfgs, vec!["loom".to_owned()]);

        // `opt-level` decides no predicate, and a probe handed every flag would fail on the first
        // one the compiler refuses in this position.
        assert_eq!(build.codegen, vec!["target-feature=+avx2".to_owned(), "panic=abort".to_owned()]);
    }

    /// A target table's flags are what cargo uses when that target is the one being built, and
    /// they replace `build.rustflags` rather than adding to them.
    #[test]
    fn a_target_table_supplies_the_flags_for_its_own_triple() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[build]\nrustflags = [\"--cfg\", \"everywhere\"]\n\n[target.wasm32-unknown-unknown]\nrustflags = [\"--cfg\", \"woven\"]\n",
        )]);
        let build = resolve(&files, &root, None, &["--target", "wasm32-unknown-unknown"]);

        assert_eq!(build.cfgs, vec!["woven".to_owned()]);
    }

    /// The variable spelling of a target table is read, and wins over the file that states it.
    ///
    /// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` is a level of cargo's rustflags precedence of its own: it
    /// applies where none of the global variables do, so a resolver that only modeled those would
    /// resolve `#[cfg(live)]` code as absent and drop every mutant in it from the population.
    #[test]
    fn the_variable_spelling_of_a_target_table_is_read_and_beats_the_file() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[build]\nrustflags = [\"--cfg\", \"everywhere\"]\n\n[target.wasm32-unknown-unknown]\nrustflags = [\"--cfg\", \"filed\"]\n",
        )]);
        let environment = Environment {
            target_rustflags: core::iter::once(("WASM32_UNKNOWN_UNKNOWN".to_owned(), "--cfg live".to_owned())).collect(),
            ..empty(&root)
        };
        let extra = ["--target".to_owned(), "wasm32-unknown-unknown".to_owned()];
        let build = Build::resolve_in(&root, None, &extra, &environment, &files.reader());

        assert_eq!(build.cfgs, vec!["live".to_owned()]);
    }

    /// The variable is read even when no configuration file names that triple at all, which is the
    /// case a reader that only ever walked the `[target.…]` tables could not reach.
    #[test]
    fn a_target_variable_applies_with_no_table_to_hang_it_on() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"everywhere\"]\n")]);
        let environment = Environment {
            target_rustflags: core::iter::once(("WASM32_UNKNOWN_UNKNOWN".to_owned(), "--cfg live".to_owned())).collect(),
            ..empty(&root)
        };
        let extra = ["--target".to_owned(), "wasm32-unknown-unknown".to_owned()];

        assert_eq!(
            Build::resolve_in(&root, None, &extra, &environment, &files.reader()).cfgs,
            vec!["live".to_owned()]
        );

        // A variable naming some other triple is not in force and decides nothing.
        let elsewhere = Environment {
            target_rustflags: core::iter::once(("AARCH64_APPLE_DARWIN".to_owned(), "--cfg live".to_owned())).collect(),
            ..empty(&root)
        };

        assert_eq!(
            Build::resolve_in(&root, None, &extra, &elsewhere, &files.reader()).cfgs,
            vec!["everywhere".to_owned()]
        );
    }

    /// The variable names its triple the way cargo spells a configuration key as a variable.
    #[test]
    fn a_triple_is_spelled_into_a_variable_name_the_way_cargo_spells_it() {
        assert_eq!(variable_component("x86_64-unknown-linux-gnu"), "X86_64_UNKNOWN_LINUX_GNU");
        assert_eq!(variable_component("thumbv8m.main-none-eabi"), "THUMBV8M_MAIN_NONE_EABI");
    }

    /// Every `CARGO_TARGET_…_RUSTFLAGS` in the environment is read, since the triple in force is
    /// not known until the configuration has been.
    #[test]
    fn the_target_specific_variables_are_read_by_enumeration() {
        let environment = Environment::read(
            |name| match name {
                "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS" => Ok("--cfg live".to_owned()),
                _other => Err(env::VarError::NotPresent),
            },
            [
                "CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS".to_owned(),
                "CARGO_TARGET_DIR".to_owned(),
                "RUSTFLAGS".to_owned(),
            ],
        );

        assert_eq!(environment.target_flags("wasm32-unknown-unknown"), Some("--cfg live"));
        assert_eq!(environment.target_flags("x86_64-unknown-linux-gnu"), None);
        assert_eq!(environment.target_rustflags.len(), 1, "a variable that is not one was read");
    }

    /// A `cfg(…)` table is in force only when its own predicate holds, which is a question about
    /// the target being resolved. The names it would set are left unanswerable, so the code they
    /// gate stays in the population instead of being deleted on a guess.
    #[test]
    fn a_predicate_gated_table_leaves_its_names_unanswerable() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[build]\nrustflags = [\"--cfg\", \"everywhere\"]\n\n[target.'cfg(target_os = \"redox\")']\nrustflags = [\"--cfg\", \"sometimes\"]\n",
        )]);
        let build = resolve(&files, &root, None, &[]);

        assert_eq!(build.cfgs, vec!["everywhere".to_owned()]);
        assert_eq!(build.undecided, vec!["sometimes".to_owned()]);
    }

    #[test]
    fn a_valued_predicate_in_a_gated_table_leaves_its_bare_name_unanswerable() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[target.'cfg(target_os = \"redox\")']\nrustflags = [\"--cfg\", \"flavor=\\\"strawberry\\\"\"]\n",
        )]);
        let build = resolve(&files, &root, None, &[]);

        assert_eq!(build.undecided, vec!["flavor".to_owned()]);
    }

    /// Cargo joins the triple's table with every `cfg(…)` table whose predicate holds for the
    /// target it is building. Looking the triple up alone means the flags of a workspace that
    /// configures itself through `cfg(…)` — the common spelling for "every unix" — never reach the
    /// probe, so the predicates they decide are answered from the compiler's own defaults instead.
    #[test]
    fn a_matching_predicate_table_is_joined_with_the_triples_own() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[target.wasm32-unknown-unknown]\nrustflags = [\"--cfg\", \"triple\"]\n\n\
             [target.'cfg(target_family = \"wasm\")']\nrustflags = [\"--cfg\", \"family\"]\n\n\
             [target.'cfg(target_os = \"linux\")']\nrustflags = [\"--cfg\", \"elsewhere\"]\n",
        )]);
        let build = resolve(&files, &root, None, &["--target", "wasm32-unknown-unknown"]);

        assert!(build.cfgs.contains(&"triple".to_owned()), "{:?}", build.cfgs);
        assert!(build.cfgs.contains(&"family".to_owned()), "{:?}", build.cfgs);

        // The table whose predicate is false for this target decides nothing, and is not in force
        // either, so it stays unanswerable rather than becoming a name the build passes.
        assert!(!build.cfgs.contains(&"elsewhere".to_owned()), "{:?}", build.cfgs);
        assert_eq!(build.undecided, vec!["elsewhere".to_owned()]);

        // A table this run does read is decided, so nothing about it is left hanging.
        assert!(!build.undecided.contains(&"family".to_owned()));
    }

    /// `-C debug-assertions`, `-C panic` and `-C target-feature` each decide a predicate exactly as
    /// a `--cfg` does. A table that sets one and is not the table this build reads leaves that
    /// predicate answered by the profile chain or by the compiler's own default, which is an answer
    /// about a different compilation — so the name is unanswerable instead.
    #[test]
    fn a_table_this_build_does_not_read_leaves_its_codegen_predicates_unanswerable() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[target.wasm32-unknown-unknown]\nrustflags = [\"-C\", \"debug-assertions=off\", \"-C\", \"panic=abort\", \"-C\", \"target-feature=+simd128\"]\n",
        )]);
        let build = resolve(&files, &root, None, &[]);

        assert_eq!(
            build.undecided,
            vec!["debug_assertions".to_owned(), "panic".to_owned(), "target_feature".to_owned()]
        );
    }

    /// `CARGO_BUILD_RUSTFLAGS` is the environment spelling of `build.rustflags`, so it belongs in
    /// that slot rather than above the target tables. Ranking it higher means probing with one set
    /// of flags while cargo builds with another, and whichever set carries a `--cfg` then decides
    /// predicates the other contradicts.
    #[test]
    fn the_build_rustflags_variable_ranks_below_the_target_tables() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[target.wasm32-unknown-unknown]\nrustflags = [\"--cfg\", \"tabled\"]\n",
        )]);
        let environment = Environment {
            target: Some("wasm32-unknown-unknown".to_owned()),
            build_rustflags: Some("--cfg from_the_variable".to_owned()),
            ..empty(&root)
        };
        let build = Build::resolve_in(&root, None, &[], &environment, &files.reader());

        assert_eq!(build.cfgs, vec!["tabled".to_owned()]);
    }

    /// The slot it does hold is the one `build.rustflags` holds, and it outranks the file there:
    /// an environment variable is the more specific statement of the same setting.
    #[test]
    fn the_build_rustflags_variable_outranks_the_configured_build_rustflags() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"configured\"]\n")]);
        let environment = Environment {
            build_rustflags: Some("--cfg from_the_variable".to_owned()),
            ..empty(&root)
        };
        let build = Build::resolve_in(&root, None, &[], &environment, &files.reader());

        assert_eq!(build.cfgs, vec!["from_the_variable".to_owned()]);

        // And `RUSTFLAGS` still outranks it, since that is a different setting and a higher slot.
        let outranked = Build::resolve_in(
            &root,
            None,
            &[],
            &Environment {
                rustflags: Some("--cfg plain".to_owned()),
                build_rustflags: Some("--cfg from_the_variable".to_owned()),
                ..empty(&root)
            },
            &files.reader(),
        );

        assert_eq!(outranked.cfgs, vec!["plain".to_owned()]);
    }

    #[test]
    fn the_environment_outranks_the_configuration_files() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"configured\"]\n")]);
        let environment = Environment {
            rustflags: Some("--cfg loom -C debug-assertions=off".to_owned()),
            ..empty(&root)
        };
        let build = Build::resolve_in(&root, None, &[], &environment, &files.reader());

        assert_eq!(build.cfgs, vec!["loom".to_owned()]);
        assert_eq!(build.debug_assertions, Some(false), "the flags say so outright");
    }

    #[test]
    fn cargo_build_rustflags_are_used_when_the_other_variables_are_absent() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"configured\"]\n")]);
        let environment = Environment {
            build_rustflags: Some("--cfg environment".to_owned()),
            ..empty(&root)
        };

        assert_eq!(
            Build::resolve_in(&root, None, &[], &environment, &files.reader()).cfgs,
            vec!["environment"]
        );
    }

    #[test]
    fn target_table_uncertainty_is_sorted_deduplicated_and_excludes_the_chosen_flags() {
        let (files, root) = tree(&[(
            ".cargo/config.toml",
            "[target.chosen]\nrustflags=[\"--cfg\", \"same\"]\n\
             [target.z]\nrustflags=[\"--cfg\", \"maybe\", \"--cfg\", \"maybe\"]\n\
             [target.a]\nrustflags=[\"--cfg\", \"alpha\"]\n",
        )]);
        let build = resolve(&files, &root, None, &["--target", "chosen"]);

        assert_eq!(build.cfgs, vec!["same"]);
        assert_eq!(build.undecided, vec!["alpha", "maybe"]);
    }

    /// The encoded variable is what cargo writes when a flag contains a space, and it outranks the
    /// space-separated one; splitting it on spaces would tear one flag into two.
    #[test]
    fn encoded_flags_are_split_on_the_unit_separator() {
        let (files, root) = tree(&[]);
        let environment = Environment {
            encoded_rustflags: Some("--cfg\u{1f}flavor=\"two words\"\u{1f}".to_owned()),
            rustflags: Some("--cfg ignored".to_owned()),
            ..empty(&root)
        };
        let build = Build::resolve_in(&root, None, &[], &environment, &files.reader());

        assert_eq!(build.cfgs, vec!["flavor=\"two words\"".to_owned()]);
    }

    #[test]
    fn flag_value_parsing_requires_exact_spellings_and_keeps_order() {
        let args = [
            "--cfg",
            "one",
            "--cfg=two",
            "--cfg-dir=wrong",
            "--cfg",
            "three",
            "--cfg",
            "--cfg=four",
        ]
        .map(ToOwned::to_owned);

        assert_eq!(valued(&args, "--cfg"), vec!["one", "two", "three", "--cfg=four"]);
    }

    #[test]
    fn codegen_options_accept_every_rustc_spelling_but_only_cfg_relevant_values() {
        let flags = [
            "-C",
            "target-feature=+avx2",
            "--codegen",
            "panic=abort",
            "-Cdebug-assertions",
            "--codegen=target-feature=-sse",
            "-C",
            "opt-level=3",
        ]
        .map(ToOwned::to_owned);

        assert_eq!(codegen(&flags), vec!["target-feature=+avx2", "panic=abort", "target-feature=-sse"]);
        assert_eq!(assertions(&flags), Some(true));
    }

    #[test]
    fn debug_assertion_flags_use_the_last_recognised_exact_value() {
        for enabled in ["y", "yes", "on", "true"] {
            assert_eq!(assertions(&["-C".to_owned(), format!("debug-assertions={enabled}")]), Some(true));
        }
        for disabled in ["n", "no", "off", "false"] {
            assert_eq!(
                assertions(&["--codegen".to_owned(), format!("debug-assertions={disabled}")]),
                Some(false)
            );
        }
        assert_eq!(
            assertions(&["-Cdebug-assertions=true", "-Cdebug-assertions=perhaps", "-Cdebug-assertions=false"].map(ToOwned::to_owned)),
            Some(false)
        );
        assert_eq!(assertions(&["-Cdebug-assertions=perhaps".to_owned()]), None);
        assert_eq!(assertions(&["-Cdebug-assertions-extra=true".to_owned()]), None);
        assert_eq!(assertions(&["-C".to_owned()]), None);
        assert!(options(&["-C".to_owned()]).next().is_none());
    }

    #[test]
    fn release_shorthand_must_match_exactly() {
        assert_eq!(named_profile(&["-r".to_owned()]).as_deref(), Some("release"));
        assert_eq!(named_profile(&["--release".to_owned()]).as_deref(), Some("release"));
        assert_eq!(named_profile(&["-really-not-release".to_owned()]), None);
    }

    #[test]
    fn host_output_parsing_requires_the_host_field() {
        assert_eq!(
            parse_host("rustc 1.0\nhost:   x86_64-example\nrelease: 1.0\n").as_deref(),
            Some("x86_64-example")
        );
        assert_eq!(parse_host("rustc 1.0\ntarget: x86_64-example\n"), None);
    }

    #[test]
    fn oct25_host_lookup_owns_cache_and_preserves_outer_asked_about_policy() {
        let with_target = CargoConfig {
            tables: vec![(
                toml::from_str("[target.host]\nrustflags=[]\n").expect("the fixture parses"),
                "synthetic/.cargo/config.toml".into(),
            )],
            ..CargoConfig::default()
        };
        for (config, asked) in [(&with_target, false), (&CargoConfig::default(), true)] {
            let cache = std::sync::OnceLock::new();
            assert_eq!(
                host_triple(config, asked, &cache, || Some("host: owned-triple\n".into())),
                Some("owned-triple")
            );
            assert_eq!(
                host_triple(config, asked, &cache, || panic!("a populated cache must not query again")),
                Some("owned-triple")
            );
        }
        let cache = std::sync::OnceLock::new();
        assert_eq!(
            host_triple(&CargoConfig::default(), false, &cache, || panic!("no target was requested")),
            None
        );
        assert!(
            cache.get().is_none(),
            "skipping an unrequested query must not poison the owned cache"
        );
    }

    #[test]
    fn oct25_native_host_output_preserves_runner_failure_as_none() {
        assert_eq!(read_host_output_using(|| Err(std::io::ErrorKind::PermissionDenied.into())), None);
    }

    #[test]
    fn oct26_host_output_preserves_successful_stdout_before_host_parsing() {
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: b"host: scripted-target\ninvalid: \xff\n".to_vec(),
            stderr: b"not the host output".to_vec(),
        };
        assert_eq!(
            read_host_output_using(|| Ok(output)),
            Some("host: scripted-target\ninvalid: \u{fffd}\n".to_owned())
        );
    }

    /// A run that names no profile builds with `cargo test`, whose profile inherits `dev`.
    #[test]
    fn the_default_profile_has_debug_assertions_on() {
        let (files, root) = tree(&[]);

        assert_eq!(resolve(&files, &root, None, &[]).debug_assertions, Some(true));
    }

    #[test]
    fn the_release_profile_has_them_off() {
        let (files, root) = tree(&[]);

        assert_eq!(resolve(&files, &root, Some("release"), &[]).debug_assertions, Some(false));
        assert_eq!(resolve(&files, &root, None, &["--release"]).debug_assertions, Some(false));
        assert_eq!(resolve(&files, &root, None, &["--profile", "bench"]).debug_assertions, Some(false));
    }

    /// A passthrough `--profile` is the run's own last word, above whatever was configured.
    #[test]
    fn a_passthrough_profile_outranks_the_configured_one() {
        let (files, root) = tree(&[]);

        assert_eq!(
            resolve(&files, &root, Some("dev"), &["--profile=release"]).debug_assertions,
            Some(false)
        );
    }

    #[test]
    fn a_custom_profile_follows_what_it_inherits() {
        let (files, root) = tree(&[(
            "Cargo.toml",
            "[workspace]\n\n[profile.mutants]\ninherits = \"release\"\n\n[profile.loud]\ninherits = \"dev\"\n",
        )]);

        assert_eq!(resolve(&files, &root, Some("mutants"), &[]).debug_assertions, Some(false));
        assert_eq!(resolve(&files, &root, Some("loud"), &[]).debug_assertions, Some(true));
    }

    #[test]
    fn a_profile_that_switches_them_on_is_believed_over_what_it_inherits() {
        let (files, root) = tree(&[(
            "Cargo.toml",
            "[workspace]\n\n[profile.mutants]\ninherits = \"release\"\ndebug-assertions = true\n",
        )]);

        assert_eq!(resolve(&files, &root, Some("mutants"), &[]).debug_assertions, Some(true));
    }

    #[test]
    fn the_underscore_spelling_of_debug_assertions_is_accepted() {
        let (files, root) = tree(&[(
            "Cargo.toml",
            "[workspace]\n\n[profile.mutants]\ninherits = \"release\"\ndebug_assertions = true\n",
        )]);

        assert_eq!(resolve(&files, &root, Some("mutants"), &[]).debug_assertions, Some(true));
    }

    /// The cargo configuration can override the manifest's profile tables, so it is asked first.
    #[test]
    fn a_configured_profile_overrides_the_manifest() {
        let (files, root) = tree(&[
            ("Cargo.toml", "[workspace]\n\n[profile.release]\ndebug-assertions = true\n"),
            (".cargo/config.toml", "[profile.release]\ndebug-assertions = false\n"),
        ]);

        assert_eq!(resolve(&files, &root, Some("release"), &[]).debug_assertions, Some(false));
    }

    /// A profile nothing describes is unanswerable rather than assumed, because assuming either
    /// answer deletes one half of every `#[cfg(debug_assertions)]` from the population.
    #[test]
    fn a_profile_that_cannot_be_followed_is_left_unanswered() {
        let (files, root) = tree(&[("Cargo.toml", "[workspace]\n")]);

        assert_eq!(resolve(&files, &root, Some("nowhere"), &[]).debug_assertions, None);
    }

    #[test]
    fn a_missing_parent_is_not_replaced_with_the_empty_profile() {
        let (files, root) = tree(&[(
            "Cargo.toml",
            "[workspace]\n\n[profile.custom]\n\n[profile.\"\"]\ndebug-assertions = true\n",
        )]);

        assert_eq!(resolve(&files, &root, Some("custom"), &[]).debug_assertions, None);
    }

    /// A profile that inherits from itself is malformed, and must not spin.
    #[test]
    fn a_cyclic_profile_chain_terminates() {
        let (files, root) = tree(&[(
            "Cargo.toml",
            "[workspace]\n\n[profile.a]\ninherits = \"b\"\n\n[profile.b]\ninherits = \"a\"\n",
        )]);

        assert_eq!(resolve(&files, &root, Some("a"), &[]).debug_assertions, None);
    }

    fn profile_chain(length: usize, switched_at: usize) -> String {
        use core::fmt::Write as _;
        let mut manifest = String::from("[workspace]\n");
        for index in 0..=length {
            let _ = writeln!(manifest, "\n[profile.p{index}]");
            if index < length {
                let _ = writeln!(manifest, "inherits = \"p{}\"", index + 1);
            }
            if index == switched_at {
                manifest.push_str("debug-assertions = true\n");
            }
        }
        manifest
    }

    #[test]
    fn profile_chain_iteration_starts_at_zero_and_ends_before_the_limit() {
        for (switched_at, expected) in [(0, Some(true)), (PROFILE_DEPTH - 1, Some(true)), (PROFILE_DEPTH, None)] {
            let manifest = profile_chain(PROFILE_DEPTH, switched_at);
            let (files, root) = tree(&[("Cargo.toml", &manifest)]);

            assert_eq!(resolve(&files, &root, Some("p0"), &[]).debug_assertions, expected);
        }
    }

    /// A malformed configuration file says nothing rather than stopping discovery, which is the
    /// same direction every other uncertainty here resolves in.
    #[test]
    fn an_unparsable_configuration_file_is_ignored() {
        let (files, root) = tree(&[(".cargo/config.toml", "[build\ntarget =\n")]);

        assert_eq!(resolve(&files, &root, None, &[]).target, None);
    }

    #[test]
    fn a_non_utf8_manifest_leaves_the_default_profile_assertions_unchanged() {
        let (mut files, root) = tree(&[]);
        let _previous = files.0.insert(root.join("Cargo.toml"), vec![0xff]);

        assert_eq!(resolve(&files, &root, None, &[]).debug_assertions, Some(true));
        assert_eq!(resolve(&files, &root, Some("release"), &[]).debug_assertions, Some(false));
    }

    #[test]
    fn the_probe_command_line_carries_every_setting() {
        let build = Build {
            target: Some("wasm32-unknown-unknown".to_owned()),
            cfgs: vec!["loom".to_owned()],
            codegen: vec!["target-feature=+atomics".to_owned()],
            debug_assertions: Some(false),
            undecided: Vec::new(),
            several_targets: false,
        };

        assert_eq!(
            build.probe_args(),
            vec![
                "--print",
                "cfg",
                "--target",
                "wasm32-unknown-unknown",
                "-C",
                "debug-assertions=off",
                "-C",
                "target-feature=+atomics",
                "--cfg",
                "loom",
            ]
        );

        // An unanswered profile leaves the flag off entirely, so the compiler answers with its own
        // default and the name is marked unanswerable by the set that is built from it.
        assert!(
            !Build::default()
                .probe_args()
                .iter()
                .any(|argument| argument.starts_with("debug-assertions"))
        );
    }
}
