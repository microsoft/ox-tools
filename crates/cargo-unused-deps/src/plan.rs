// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Cargo's local plan and compiler artifact joins.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_metadata::{Metadata, Package};
use ohno::IntoAppError;
use serde::Deserialize;
use serde_json::Value;

use crate::Result;
use crate::attest::{self, EmitMode, Invocation, PanicStrategy};
use crate::edges::{
    Applicability, Edge, Job, Observation, Phase, PlatformContext, Platforms, Role, Slot, Target, Variant, platform_context, platform_key,
};

#[derive(Deserialize)]
struct Graph {
    version: u8,
    units: Vec<Unit>,
    roots: Vec<usize>,
}

#[derive(Deserialize)]
struct Unit {
    pkg_id: String,
    target: CargoTarget,
    profile: Value,
    platform: Option<String>,
    mode: String,
    features: BTreeSet<String>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    index: usize,
    extern_crate_name: String,
    public: bool,
    noprelude: bool,
    nounused: bool,
}

#[derive(Debug, Deserialize)]
struct CargoTarget {
    kind: Vec<String>,
    crate_types: Vec<String>,
    name: String,
    src_path: PathBuf,
    test: bool,
}

#[derive(Deserialize)]
pub(super) struct Artifact {
    package_id: String,
    manifest_path: PathBuf,
    target: CargoTarget,
    profile: Value,
    features: BTreeSet<String>,
    filenames: Vec<PathBuf>,
    fresh: bool,
}

pub(super) fn portable_path(root: &Path, path: &Path) -> Result<String> {
    let path = dunce::simplified(path)
        .strip_prefix(dunce::simplified(root))
        .into_app_err("Cargo path escapes its declared source root")?;
    let mut parts = Vec::new();
    for component in path.components() {
        let std::path::Component::Normal(part) = component else {
            ohno::bail!("Cargo path cannot be represented relative to its source root");
        };
        let part = part.to_str().ok_or_else(|| ohno::app_err!("non-Unicode Cargo source path"))?;
        #[cfg(not(windows))]
        if part.contains('\\') {
            ohno::bail!("non-portable Cargo path component {part:?}");
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

/// Drops URL user information (such as `git@` or credentials) so source identities are portable.
fn portable_source(repr: &str) -> String {
    let Some((scheme, tail)) = repr.split_once("://") else {
        return repr.to_owned();
    };
    let authority = tail.split('/').next().unwrap_or(tail);
    authority
        .rfind('@')
        .map_or_else(|| repr.to_owned(), |at| format!("{scheme}://{}", &tail[at + 1..]))
}

pub(super) struct Packages<'a> {
    pub metadata: &'a Metadata,
    pub ids: BTreeMap<String, String>,
}

impl<'a> Packages<'a> {
    pub(super) fn new(metadata: &'a Metadata) -> Self {
        let mut ids = BTreeMap::new();
        for package in &metadata.packages {
            let id = if let Some(source) = &package.source {
                format!("{}#{}@{}", portable_source(&source.repr), package.name, package.version)
            } else {
                let path = portable_path(metadata.workspace_root.as_std_path(), package.manifest_path.as_std_path())
                    .unwrap_or_else(|_| package.manifest_path.to_string());
                format!("path:{path}#{}@{}", package.name, package.version)
            };
            ids.insert(package.id.repr.clone(), id);
        }
        Self { metadata, ids }
    }

    fn package(&self, id: &str) -> Result<&Package> {
        self.metadata
            .packages
            .iter()
            .find(|package| package.id.repr == id)
            .ok_or_else(|| ohno::app_err!("Cargo reported a package absent from resolved metadata"))
    }

    fn target(&self, id: &str, target: &CargoTarget) -> Result<Target> {
        let package = self.package(id)?;
        let root = package
            .manifest_path
            .parent()
            .ok_or_else(|| ohno::app_err!("package manifest has no parent"))?;
        let source = normalized(&target.src_path)?;
        let source = portable_path(root.as_std_path(), &source).or_else(|_| {
            portable_path(self.metadata.workspace_root.as_std_path(), &source).map_or_else(
                |_| {
                    source
                        .to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| ohno::app_err!("non-Unicode Cargo source path"))
                },
                |path| Ok(format!("workspace:{path}")),
            )
        })?;
        Ok(Target {
            package: self.ids[id].clone(),
            kind: target.kind.clone(),
            crate_types: target.crate_types.clone(),
            name: target.name.clone(),
            source,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Bucket {
    pub job: Job,
    pub count: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Harnesses {
    pub target: Target,
    pub count: usize,
}

#[derive(Debug)]
pub(super) struct CheckEvidence {
    pub phase: Phase,
    pub expected: Vec<Bucket>,
    pub harnesses: Vec<Harnesses>,
    pub observed: Vec<Observation>,
}

impl CheckEvidence {
    fn validate(&self, app: &Applicability<'_>, empty_plain: bool) -> Result<()> {
        if empty_plain && (!self.observed.is_empty() || !self.harnesses.is_empty() || !self.expected.is_empty()) {
            ohno::bail!("unexpected compiler observations or rows for empty Cargo plain plan");
        }
        if self.phase == Phase::Doctests || self.expected.is_empty() && !(empty_plain && self.phase == Phase::Plain) {
            ohno::bail!("missing or invalid check plan for {:?}", self.phase);
        }
        let mut counts = BTreeMap::new();
        let mut harnesses = BTreeMap::new();
        for (index, observation) in self.observed.iter().enumerate() {
            if observation.phase != self.phase
                || observation.id != format!("{index}")
                || !matches!(observation.job.consumer.mode.as_str(), "check" | "build" | "test")
            {
                ohno::bail!("duplicate or wrong-phase compiler job {}", observation.id);
            }
            app.validate(observation)?;
            *counts.entry(observation.job.clone()).or_default() += 1;
            if observation.test_harness {
                *harnesses.entry(observation.job.consumer.target.clone()).or_default() += 1;
            }
        }
        if !self.expected.iter().map(|bucket| (&bucket.job, &bucket.count)).eq(counts.iter()) {
            ohno::bail!("compiler jobs do not cover the {:?} Cargo plan multiset", self.phase);
        }
        if !self.harnesses.iter().map(|row| (&row.target, &row.count)).eq(harnesses.iter()) {
            ohno::bail!(
                "actual harnesses do not match requested target coverage for {:?}: expected {:?}, got {harnesses:?}",
                self.phase,
                self.harnesses
            );
        }
        Ok(())
    }
}

/// Projects a compile profile onto the fields that both the unit graph and artifact records
/// represent comparably. The full plan profile still distinguishes jobs; test and panic
/// settings are checked from separate evidence.
fn profile(info: &Value) -> Result<String> {
    let mut fields = Vec::new();
    for key in ["opt_level", "debuginfo", "debug_assertions", "overflow_checks"] {
        let field = info
            .get(key)
            .ok_or_else(|| ohno::app_err!("Cargo compile profile is missing {key}"))?;
        if !field.is_number()
            && !field.is_boolean()
            && !field.as_str().is_some_and(|value| {
                matches!(
                    value,
                    "0" | "1" | "2" | "3" | "s" | "z" | "none" | "limited" | "full" | "line-tables-only" | "line-directives-only"
                )
            })
        {
            ohno::bail!("unsupported Cargo compile profile field {key}");
        }
        fields.push(field.clone());
    }
    Ok(Value::Array(fields).to_string())
}

struct Plan {
    jobs: Vec<Job>,
    expected: Vec<Bucket>,
    harnesses: Vec<Harnesses>,
    harness_jobs: BTreeMap<Target, BTreeSet<Job>>,
    plain_roots: BTreeSet<Job>,
    empty_plain: bool,
}

impl Plan {
    fn parse(graph: Graph, packages: &Packages<'_>, selected: &BTreeSet<String>, phase: Phase) -> Result<Self> {
        // Roots in a graph without units fail as unknown plain unit indexes below.
        let empty_plain = phase == Phase::Plain && graph.units.is_empty();
        if graph.version != 1 || graph.roots.is_empty() && !empty_plain {
            ohno::bail!("missing or unsupported Cargo unit graph");
        }
        let variants: Vec<_> = graph
            .units
            .iter()
            .map(|unit| {
                Ok(Variant {
                    target: packages.target(&unit.pkg_id, &unit.target)?,
                    mode: unit.mode.clone(),
                    features: unit.features.clone(),
                    profile: profile(&unit.profile)?,
                    plan_profile: unit.profile.to_string(),
                    platform: unit.platform.clone(),
                })
            })
            .collect::<Result<_>>()?;
        let mut jobs = BTreeMap::new();
        let mut buckets = BTreeMap::new();
        for (index, (unit, variant)) in graph.units.iter().zip(&variants).enumerate() {
            if !selected.contains(&variant.target.package)
                || variant.mode == "run-custom-build"
                || phase == Phase::Doctests && variant.mode != "doctest"
            {
                continue;
            }
            if !matches!(variant.mode.as_str(), "check" | "build" | "test" | "doctest") {
                ohno::bail!("unsupported compiler mode {} for {}", variant.mode, variant.target.name);
            }
            let mut edges = Vec::new();
            for dep in &unit.dependencies {
                let producer = variants
                    .get(dep.index)
                    .ok_or_else(|| ohno::app_err!("unknown Cargo producer unit"))?;
                // Cargo runs build scripts and builds binaries and static or C dynamic libraries first, but passes
                // only linkable libraries as externs.
                if !producer.target.kind.iter().any(|kind| crate::edges::linkable(kind)) {
                    continue;
                }
                edges.push(Edge {
                    alias: dep.extern_crate_name.clone(),
                    producer: producer.clone(),
                    public: dep.public,
                    no_prelude: dep.noprelude,
                    no_unused: dep.nounused,
                });
            }
            edges.sort();
            let job = Job {
                consumer: variant.clone(),
                edges,
            };
            *buckets.entry(job.clone()).or_default() += 1;
            jobs.insert(index, job);
        }
        let mut harnesses = BTreeMap::new();
        let mut harness_jobs: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        let plain_roots = if phase == Phase::Plain {
            plain_roots(&graph, packages, selected, &jobs)?
        } else {
            BTreeSet::new()
        };
        if phase == Phase::AllTargets {
            for index in graph.roots {
                let unit = graph.units.get(index).ok_or_else(|| ohno::app_err!("unknown Cargo root unit"))?;
                let target = &variants[index].target;
                // #[gamma::skip(try.propagate_to_unwrap, reason = "packages.target already resolved this unit's pkg_id through packages.package when building its variant, and both look it up in the same immutable metadata, so this lookup cannot fail", tag = "equivalent")]
                let package = packages.package(&unit.pkg_id)?;
                // #[gamma::skip(iter.any_to_all, reason = "Cargo reports a build script target with exactly one kind, custom-build, and never mixes custom-build with other kinds, so any and all agree on every target kind list", tag = "equivalent")]
                if selected.contains(&target.package)
                    && !target.kind.iter().any(|kind| kind == "custom-build")
                    && requested_harness(package, target, unit.target.test)?
                {
                    let job = jobs
                        .get(&index)
                        .ok_or_else(|| ohno::app_err!("no compiler job for requested target {}", target.name))?;
                    harness_jobs.entry(target.clone()).or_default().insert(job.clone());
                }
            }
            for target in harness_jobs.keys() {
                harnesses.insert(target.clone(), 1);
            }
        }
        Ok(Self {
            jobs: jobs.into_values().collect(),
            expected: buckets.into_iter().map(|(job, count)| Bucket { job, count }).collect(),
            harnesses: harnesses.into_iter().map(|(target, count)| Harnesses { target, count }).collect(),
            harness_jobs,
            plain_roots,
            empty_plain,
        })
    }

    fn verify_observations(&self, observed: &[Observation]) -> Result<()> {
        let ordinary: BTreeSet<_> = observed
            .iter()
            .filter(|job| job.role().is_ok_and(|role| role == Role::Ordinary))
            .map(|job| &job.job)
            .collect();
        if let Some(job) = self.plain_roots.iter().find(|job| !ordinary.contains(job)) {
            ohno::bail!(
                "plain phase did not cover the requested production target {}",
                job.consumer.target.name
            );
        }
        for job in observed.iter().filter(|job| job.test_harness) {
            let target = &job.job.consumer.target;
            if self.harness_jobs.get(target).is_none_or(|buckets| !buckets.contains(&job.job)) {
                ohno::bail!("actual harness does not match the requested Cargo job bucket for {}", target.name);
            }
        }
        Ok(())
    }
}

fn production_kind(kind: &str) -> bool {
    matches!(kind, "bin" | "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
}

fn plain_roots(graph: &Graph, packages: &Packages<'_>, selected: &BTreeSet<String>, jobs: &BTreeMap<usize, Job>) -> Result<BTreeSet<Job>> {
    let mut pending = graph.roots.clone();
    let mut reachable = BTreeSet::new();
    while let Some(index) = pending.pop() {
        if reachable.insert(index) {
            let unit = graph
                .units
                .get(index)
                .ok_or_else(|| ohno::app_err!("unknown Cargo plain unit index"))?;
            pending.extend(unit.dependencies.iter().map(|edge| edge.index));
        }
    }
    if reachable.len() != graph.units.len() {
        ohno::bail!("orphan units in Cargo plain plan");
    }

    let mut targets = BTreeSet::new();
    let mut roots = BTreeSet::new();
    for &index in &graph.roots {
        let unit = &graph.units[index];
        let job = jobs.get(&index).ok_or_else(|| ohno::app_err!("unexpected Cargo plain root"))?;
        if !matches!(unit.mode.as_str(), "check" | "build") {
            ohno::bail!("unexpected Cargo plain root mode {}", unit.mode);
        }
        targets.insert(&job.consumer.target);
        roots.insert(job.clone());
    }
    let mut metadata_roots = BTreeSet::new();
    for package in packages.metadata.workspace_packages() {
        let id = &package.id.repr;
        if !selected.contains(&packages.ids[id]) {
            continue;
        }
        for target in &package.targets {
            let kind: Vec<_> = target.kind.iter().map(ToString::to_string).collect();
            // #[gamma::skip(iter.any_to_all, reason = "Cargo metadata gives every target a nonempty kind list that is either entirely production crate types (library, Rust library, dynamic library, C dynamic library, static library, proc-macro) or a single bin, example, test, bench or custom-build kind, so any and all agree", tag = "equivalent")]
            if !kind.iter().any(|kind| production_kind(kind)) {
                continue;
            }
            // #[gamma::skip(iter.any_to_all, reason = "Cargo metadata reports a binary target with the single kind bin and never lists bin beside another kind, so any and all agree on every production kind list", tag = "equivalent")]
            let binary = kind.iter().any(|kind| kind == "bin");
            // The recipe enables every local feature. Dependency feature requirements
            // depend on Cargo's exact selection and compile platforms, not the unified
            // features in cargo metadata, so Cargo's root list decides those.
            if binary
                && target
                    .required_features
                    .iter()
                    .any(|feature| !feature.contains('/') && !package.features.contains_key(feature))
            {
                continue;
            }
            if targets
                .iter()
                .any(|root| root.package == packages.ids[id] && root.kind == kind && root.name == target.name)
            {
                // #[gamma::skip(bool_expr.negate, reason = "Packages::target builds the target identity only from kind, crate types, name and src_path and never reads the test flag, so negating it cannot change the inserted target", tag = "equivalent")]
                metadata_roots.insert(packages.target(
                    id,
                    &CargoTarget {
                        kind,
                        crate_types: target.crate_types.iter().map(ToString::to_string).collect(),
                        name: target.name.clone(),
                        src_path: target.src_path.clone().into_std_path_buf(),
                        test: target.test,
                    },
                )?);
            } else if !binary || target.required_features.iter().all(|feature| !feature.contains('/')) {
                ohno::bail!("Cargo plain plan is missing eligible production target {}", target.name);
            }
        }
    }
    if targets.iter().any(|target| !metadata_roots.contains(*target)) {
        ohno::bail!("Cargo plain roots disagree with selected production targets in resolved metadata");
    }
    Ok(roots)
}

fn manifest_harness(package: &Package, target: &Target) -> Result<bool> {
    let document = crate::detect::read_manifest(package.manifest_path.as_std_path())?;
    Ok(target_option(&document, target, "harness") != Some(false))
}

fn requested_harness(package: &Package, target: &Target, tested: bool) -> Result<bool> {
    let document = crate::detect::read_manifest(package.manifest_path.as_std_path())?;
    // #[gamma::skip(iter.any_to_all, reason = "Cargo reports example and test targets with exactly one kind, and the other kind lists it reports never contain example or test, so any and all agree", tag = "equivalent")]
    let bench_default = !target.kind.iter().any(|kind| matches!(kind.as_str(), "example" | "test"));
    // --all-targets also selects benchmarks, even for test=false targets.
    let benched = target_option(&document, target, "bench").unwrap_or(bench_default);
    Ok((tested || benched) && target_option(&document, target, "harness") != Some(false))
}

fn target_option(document: &toml_edit::DocumentMut, target: &Target, key: &str) -> Option<bool> {
    // #[gamma::skip(collection.reverse_array, iter.any_to_all, reason = "Cargo reports bin, example, test and bench targets with exactly that single kind and never lists two of them together or beside a library kind, so at most one array entry matches a target and any and all agree on its kind list; iteration order cannot change which manifest section is read", tag = "equivalent")]
    for kind in ["bin", "example", "test", "bench"] {
        if target.kind.iter().any(|value| value == kind) {
            let item = document.get(kind)?;
            // Cargo accepts both `[[test]]` tables and an inline `test = [{ ... }]` array.
            let tables: Vec<&dyn toml_edit::TableLike> = match item.as_array_of_tables() {
                Some(tables) => tables.iter().map(|table| table as &dyn toml_edit::TableLike).collect(),
                None => item
                    .as_array()?
                    .iter()
                    .filter_map(|value| value.as_inline_table().map(|table| table as &dyn toml_edit::TableLike))
                    .collect(),
            };
            let explicit = tables.into_iter().find(|table| {
                table.get("name").and_then(toml_edit::Item::as_str).map_or_else(
                    || {
                        table
                            .get("path")
                            .and_then(toml_edit::Item::as_str)
                            .is_some_and(|path| Path::new(path) == Path::new(&target.source))
                    },
                    |name| name == target.name,
                )
            })?;
            return explicit.get(key).and_then(toml_edit::Item::as_bool);
        }
    }
    document.get("lib")?.get(key)?.as_bool()
}

fn artifact_matches(variant: &Variant, artifact: &Artifact, packages: &Packages<'_>) -> Result<bool> {
    // Compare cheap fields first; resolving the target canonicalizes its source path.
    Ok(artifact.features == variant.features
        && profile(&artifact.profile)? == variant.profile
        && packages.target(&artifact.package_id, &artifact.target)? == variant.target)
}

fn mode_matches(planned: &str, observed: Option<EmitMode>) -> bool {
    !matches!(
        (planned, observed),
        ("build", Some(EmitMode::Check)) | ("check", Some(EmitMode::Build))
    )
}

struct CompilerArtifacts<'a> {
    by_output: BTreeMap<PathBuf, &'a Artifact>,
    modes: BTreeMap<*const Artifact, Option<EmitMode>>,
}

impl CompilerArtifacts<'_> {
    fn mode_matches(&self, variant: &Variant, artifact: &Artifact) -> bool {
        mode_matches(&variant.mode, self.modes.get(&std::ptr::from_ref(artifact)).copied().flatten())
    }
}

fn normalized(path: &Path) -> Result<PathBuf> {
    dunce::canonicalize(path).into_app_err(format!("cannot resolve path {}", path.display()))
}

fn job_matches(
    job: &Job,
    artifact: &Artifact,
    observation: &Invocation,
    packages: &Packages<'_>,
    artifacts: &CompilerArtifacts<'_>,
    app: &Applicability<'_>,
) -> Result<bool> {
    if !artifact_matches(&job.consumer, artifact, packages)? || !artifacts.mode_matches(&job.consumer, artifact) {
        return Ok(false);
    }
    let platform = job.consumer.platform.as_deref();
    platform_context(app.platforms.ok_or_else(missing_platforms)?, platform)?;
    if !compiler_platform_matches(&observation.args, platform)? {
        return Ok(false);
    }
    extern_matches(job, &observation.args, &observation.cwd, packages, artifacts)
}

fn missing_platforms() -> ohno::AppError {
    ohno::app_err!("missing Cargo compiler platforms for compiler evidence")
}

fn compiler_platform_matches(args: &[String], expected: Option<&str>) -> Result<bool> {
    let targets = attest::values(args, "--target")?;
    // #[gamma::skip(iter.first_to_last, reason = "first is compared below only after targets.len() <= 1 short-circuits, and first and last are the same element of a list with at most one entry", tag = "equivalent")]
    let first = targets.first().copied();
    Ok(targets.len() <= 1 && platform_key(first)? == platform_key(expected)?)
}

fn extern_matches(job: &Job, args: &[String], cwd: &Path, packages: &Packages<'_>, artifacts: &CompilerArtifacts<'_>) -> Result<bool> {
    let slots = attest::externs(args)?;
    for edge in &job.edges {
        let Some(slot) = slots.get(&edge.alias) else {
            return Ok(false);
        };
        if slot.modifiers.contains("nounused") != edge.no_unused
            || slot.modifiers.contains("noprelude") != edge.no_prelude
            || slot.modifiers.contains("priv") && edge.public
            || slot.modifiers.contains("force")
        {
            return Ok(false);
        }
        let mut producer: Option<&Artifact> = None;
        for path in &slot.paths {
            let path = normalized(&cwd.join(path))?;
            let Some(&record) = artifacts.by_output.get(&path) else {
                return Ok(false);
            };
            if producer.is_some_and(|previous| !std::ptr::eq(previous, record)) {
                return Ok(false);
            }
            producer = Some(record);
        }
        let Some(producer) = producer else {
            return Ok(false);
        };
        if !artifact_matches(&edge.producer, producer, packages)? || !artifacts.mode_matches(&edge.producer, producer) {
            return Ok(false);
        }
    }
    // An edge aliased proc_macro already returned above unless its slot had a path.
    let injected = slots
        .get("proc_macro")
        .is_some_and(|slot| slot.paths.is_empty() && slot.modifiers.is_empty() && job.consumer.target.proc_macro());
    if slots.len() != job.edges.len() + usize::from(injected) {
        return Ok(false);
    }
    Ok(true)
}

fn planned_panic(job: &Job) -> Option<PanicStrategy> {
    let profile: Value = serde_json::from_str(&job.consumer.plan_profile).ok()?;
    PanicStrategy::parse(profile["panic"].as_str()?)
}

fn panic_distinguishes<'a>(jobs: impl IntoIterator<Item = &'a Job>) -> bool {
    let mut abort = false;
    let mut unwind = false;
    for job in jobs {
        match planned_panic(job) {
            Some(PanicStrategy::Abort) => abort = true,
            Some(PanicStrategy::Unwind) => unwind = true,
            None => return false,
        }
    }
    abort && unwind
}

fn default_unwind(cfg: &[cargo_platform::Cfg]) -> Option<PanicStrategy> {
    let mut values = cfg.iter().filter_map(|cfg| match cfg {
        cargo_platform::Cfg::KeyPair(key, value) if key == "panic" => Some(value.as_str()),
        _ => None,
    });
    (values.next() == Some("unwind") && values.next().is_none()).then_some(PanicStrategy::Unwind)
}

fn narrow_panic_matches(choices: &mut BTreeSet<&Job>, args: &[String], app: &Applicability<'_>) -> Result<()> {
    if !panic_distinguishes(choices.iter().copied()) {
        return Ok(());
    }
    let strategy = match attest::panic_option(args) {
        Ok(Some(strategy)) => Some(strategy),
        Ok(None) => {
            // Every candidate already matched this invocation's compile kind.
            // #[gamma::skip(iter.first_to_last, reason = "every choice passed compiler_platform_matches against these same arguments, so all choices share one platform_key, and platform_context resolves its context by that key alone", tag = "equivalent")]
            let job = choices.first();
            match (app.platforms, job) {
                (Some(platforms), Some(job)) => default_unwind(&platform_context(platforms, job.consumer.platform.as_deref())?.cfg),
                _ => None,
            }
        }
        Err(_) => None,
    };
    if let Some(strategy) = strategy {
        choices.retain(|job| planned_panic(job) == Some(strategy));
    }
    Ok(())
}

fn bind(
    plan: Plan,
    records: Vec<CompilerRecord<'_>>,
    index: &CompilerArtifacts<'_>,
    packages: &Packages<'_>,
    app: &Applicability<'_>,
    selected: &BTreeSet<String>,
    phase: Phase,
) -> Result<CheckEvidence> {
    let mut observed = Vec::new();
    for (id, capture, artifact) in records {
        let package = packages
            .ids
            .get(&artifact.package_id)
            .ok_or_else(|| ohno::app_err!("compiler artifact package is absent from resolved metadata"))?;
        let selected_package = selected.contains(package);
        if !selected_package {
            continue;
        }
        verify_compiler_input(&capture, artifact)?;
        let mut choices = BTreeSet::new();
        for job in &plan.jobs {
            if job_matches(job, artifact, &capture, packages, index, app)? {
                choices.insert(job);
            }
        }
        // #[gamma::skip(try.propagate_to_unwrap, reason = "narrow_panic_matches fails only when platform_context fails, and job_matches already resolved platform_context with the same app.platforms for every choice's platform before admitting it", tag = "equivalent")]
        narrow_panic_matches(&mut choices, &capture.args, app)?;
        let choices = choices.into_iter().collect::<Vec<_>>();
        let [job] = choices.as_slice() else {
            ohno::bail!(
                "missing or ambiguous planned compiler job for {} (phase {phase:?}, {} matches, externs {:?})",
                artifact.target.name,
                choices.len(),
                attest::externs(&capture.args)?.keys().collect::<Vec<_>>(),
            );
        };
        let test_harness = capture.args.iter().any(|arg| arg == "--test");
        // #[gamma::skip(try.propagate_to_unwrap, reason = "packages.ids already contained this package_id above, and Packages::new builds ids from exactly the package ids in the same metadata that packages.package searches, so this lookup cannot fail", tag = "equivalent")]
        let package = packages.package(&artifact.package_id)?;
        let configured_harness = manifest_harness(package, &job.consumer.target)?;
        let test_compilation = artifact.profile["test"]
            .as_bool()
            .ok_or_else(|| ohno::app_err!("Cargo artifact is missing its test profile"))?;
        if (test_compilation && configured_harness) != test_harness {
            ohno::bail!("rustc --test disagrees with Cargo artifact profile for {}", artifact.target.name);
        }
        let mut observation = Observation {
            id: id
                .into_string()
                .map_err(|name| ohno::app_err!("invalid compiler invocation token: {name:?}"))?,
            phase,
            job: (*job).clone(),
            test_harness,
            test_compilation,
            lint_unused: capture.unused,
            slots: Vec::new(),
        };
        observation.slots = slots_for(app, &observation)?;
        observed.push(observation);
    }
    canonicalize_observations(&mut observed);
    plan.verify_observations(&observed)?;
    let evidence = CheckEvidence {
        phase,
        expected: plan.expected,
        harnesses: plan.harnesses,
        observed,
    };
    evidence.validate(app, plan.empty_plain)?;
    Ok(evidence)
}

fn verify_compiler_input(capture: &Invocation, artifact: &Artifact) -> Result<()> {
    if artifact
        .manifest_path
        .parent()
        .is_none_or(|parent| dunce::simplified(parent) != dunce::simplified(&capture.manifest_dir))
        || !capture
            .args
            .iter()
            .any(|arg| dunce::simplified(&capture.cwd.join(arg)) == dunce::simplified(&artifact.target.src_path))
    {
        ohno::bail!("compiler source does not match Cargo artifact for {}", artifact.target.name);
    }
    Ok(())
}

type CompilerRecord<'a> = (OsString, Invocation, &'a Artifact);

fn compiler_records<'a>(artifacts: &'a [Artifact], captures: &Path) -> Result<(Vec<CompilerRecord<'a>>, CompilerArtifacts<'a>)> {
    let mut index = CompilerArtifacts {
        by_output: index_artifacts(artifacts)?,
        modes: BTreeMap::new(),
    };
    let output_dirs = index.by_output.keys().filter_map(|output| output.parent()).collect::<BTreeSet<_>>();
    let mut records = Vec::new();
    for entry in fs::read_dir(captures).into_app_err("cannot read compiler captures")? {
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "ReadDir yields an entry error only when the OS fails mid-enumeration of a directory it already opened; no in-process input can provoke that, and the decoding, binding and replay checks on each entry are covered by the compiler_records tests in plan/tests.rs", tag = "native-boundary")]
        let entry = entry.into_app_err("cannot enumerate compiler captures")?;
        let capture: Invocation = serde_json::from_slice(&fs::read(entry.path()).into_app_err("cannot read compiler capture")?)
            .into_app_err("cannot decode compiler capture")?;
        // A build script may run a nested Cargo, with its own target directory, that inherits the
        // wrapper environment. Binding needs an output in a directory Cargo reported an artifact in,
        // so a capture writing nowhere near the outer artifacts belongs to no outer unit.
        if !capture.outputs.iter().any(|output| {
            capture
                .cwd
                .join(output)
                .parent()
                .and_then(|dir| normalized(dir).ok())
                .is_some_and(|dir| output_dirs.contains(dir.as_path()))
        }) {
            continue;
        }
        let artifact = bind_output(&capture, &index.by_output)?;
        if artifact.fresh
            || index
                .modes
                .insert(std::ptr::from_ref(artifact), attest::emit_mode(&capture.args))
                .is_some()
        {
            ohno::bail!("fresh or replayed compiler artifact for {}", artifact.target.name);
        }
        records.push((entry.file_name(), capture, artifact));
    }
    Ok((records, index))
}

fn bind_output<'a>(capture: &Invocation, by_output: &BTreeMap<PathBuf, &'a Artifact>) -> Result<&'a Artifact> {
    let mut matching = BTreeMap::new();
    for path in &capture.outputs {
        let Ok(path) = normalized(&capture.cwd.join(path)) else {
            continue;
        };
        if let Some(artifact) = by_output.get(&path) {
            matching.insert(std::ptr::from_ref(*artifact), *artifact);
            continue;
        }
        // Cargo can copy or hardlink executables to a public name.
        for (reported, artifact) in by_output {
            if path.parent() == reported.parent()
                && path.extension() == reported.extension()
                && path
                    .extension()
                    .is_none_or(|extension| extension == std::env::consts::EXE_EXTENSION)
                && fs::read(&path).into_app_err("cannot read rustc executable")?
                    == fs::read(reported).into_app_err("cannot read Cargo executable")?
            {
                matching.insert(std::ptr::from_ref(*artifact), *artifact);
            }
        }
    }
    let [artifact] = matching.into_values().collect::<Vec<_>>()[..] else {
        ohno::bail!(
            "cannot bind distinct compiler output to a Cargo artifact for {:?}",
            capture.manifest_dir
        );
    };
    Ok(artifact)
}

pub(super) fn canonicalize_observations(observed: &mut [Observation]) {
    observed.sort_by(|left, right| {
        left.job
            .cmp(&right.job)
            .then(left.test_compilation.cmp(&right.test_compilation))
            .then(left.test_harness.cmp(&right.test_harness))
            .then(left.lint_unused.cmp(&right.lint_unused))
            .then(left.slots.cmp(&right.slots))
    });
    for (index, job) in observed.iter_mut().enumerate() {
        job.id = index.to_string();
    }
}

fn index_artifacts(artifacts: &[Artifact]) -> Result<BTreeMap<PathBuf, &Artifact>> {
    let mut by_output = BTreeMap::new();
    for artifact in artifacts {
        for output in &artifact.filenames {
            if by_output.insert(normalized(output)?, artifact).is_some() {
                ohno::bail!("Cargo reported a compiler artifact more than once");
            }
        }
    }
    Ok(by_output)
}

fn slots_for(app: &Applicability<'_>, observation: &Observation) -> Result<Vec<Slot>> {
    Ok(app
        .membership(&observation.job, observation.role()?)?
        .into_iter()
        .map(|(edge, members)| Slot {
            unused: observation.lint_unused.contains(&edge.alias),
            edge,
            members,
        })
        .collect())
}

fn project_doctest(graph: Graph, packages: &Packages<'_>, package: &str) -> Result<Job> {
    let plan = Plan::parse(graph, packages, &BTreeSet::from([package.to_owned()]), Phase::Doctests)?;
    let [job] = plan
        .jobs
        .try_into()
        .map_err(|jobs: Vec<Job>| ohno::app_err!("Cargo must plan exactly one doctest target for {package}, got {}", jobs.len()))?;
    Ok(job)
}

pub(super) fn bind_doctest(
    job: &Job,
    capture: crate::doctests::Compilation,
    artifacts: &[Artifact],
    packages: &Packages<'_>,
    app: &Applicability<'_>,
) -> Result<Observation> {
    let index = CompilerArtifacts {
        by_output: index_artifacts(artifacts)?,
        modes: BTreeMap::new(),
    };
    let platforms = app.platforms.ok_or_else(missing_platforms)?;
    let expected = match job.consumer.platform.as_deref() {
        Some(target) => target,
        None => &platform_context(platforms, None)?.tuple,
    };
    if !compiler_platform_matches(&capture.args, Some(expected))? || !extern_matches(job, &capture.args, &capture.cwd, packages, &index)? {
        ohno::bail!(
            "cannot bind doctest externs to the locked Cargo graph for {}",
            job.consumer.target.name
        );
    }
    let mut observed = Observation {
        id: capture.id,
        phase: Phase::Doctests,
        job: job.clone(),
        test_harness: capture.args.iter().any(|arg| arg == "--test"),
        test_compilation: true,
        lint_unused: capture.unused,
        slots: Vec::new(),
    };
    observed.slots = slots_for(app, &observed)?;
    Ok(observed)
}

pub(super) struct Recipe<'a> {
    pub manifest: &'a Path,
    pub selectors: &'a [OsString],
    /// This checker's executable, installed as Cargo's workspace compiler wrapper.
    pub executable: &'a Path,
}

impl Recipe<'_> {
    fn command(&self, phase: Phase) -> Command {
        let mut command = Command::new(crate::doctests::selected_cargo(|key| std::env::var_os(key)));
        command
            .arg("check")
            .arg("--manifest-path")
            .arg(dunce::simplified(self.manifest))
            .args(self.selectors);
        if phase == Phase::AllTargets {
            command.arg("--all-targets");
        }
        command.arg("--all-features");
        command
    }
}

fn unit_graph(command: &mut Command) -> Result<Graph> {
    decode_graph(&run(
        command.args(["-Z", "unstable-options", "--unit-graph"]),
        "Cargo check unit graph",
    )?)
}

fn decode_graph(graph: &[u8]) -> Result<Graph> {
    serde_json::from_slice(graph).into_app_err("malformed Cargo unit graph")
}

fn install_workspace_wrapper(command: &mut Command, executable: &Path, captures: &Path) {
    command
        .env("RUSTC_WORKSPACE_WRAPPER", executable)
        .env(attest::CAPTURE_VAR, captures);
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "dispatch only tests whether WRAPPER_VAR is present, so any value, including an empty one, routes the wrapper invocation identically", tag = "equivalent")]
    command.env(crate::evidence::WRAPPER_VAR, "1");
    let inner = std::env::var_os("RUSTC_WORKSPACE_WRAPPER")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER").filter(|value| !value.is_empty()));
    if let Some(inner) = inner {
        command.env(crate::evidence::INNER_WRAPPER_VAR, inner);
    }
}

fn ordinary_graph(command: &mut Command, executable: &Path, captures: &Path) -> Result<(Graph, Platforms)> {
    let probes = tempfile::tempdir_in(captures).into_app_err("cannot create Cargo platform probe scope")?;
    // #[gamma::skip(literal.str_to_xyzzy, reason = "the log is created inside the fresh private probe directory above and is both handed to the wrapper and read back through this same `log` path, so any nonempty file name yields the same probes", tag = "equivalent")]
    let log = probes.path().join("platforms.jsonl");
    install_workspace_wrapper(command, executable, captures);
    let graph = unit_graph(
        command
            .env(
                // #[gamma::skip(literal.str_to_xyzzy, reason = "every caller runs this graph as the first Cargo command in a target directory freshly created under the per-run evidence tempdir (plain, all-targets, doctests/<spec>), so Cargo's rustc-info cache is empty and the probes run even when this variable is not recognized", tag = "equivalent")]
                "CARGO_CACHE_RUSTC_INFO",
                // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "every caller runs this graph as the first Cargo command in a target directory freshly created under the per-run evidence tempdir (plain, all-targets, doctests/<spec>), so Cargo's rustc-info cache is empty and the probes run whether or not caching is disabled", tag = "equivalent")]
                "0",
            )
            .env(attest::PLATFORM_PROBE_VAR, &log),
    )?;
    probed_graph(graph, fs::read_to_string(log))
}

fn probed_graph(graph: Graph, records: std::io::Result<String>) -> Result<(Graph, Platforms)> {
    let records = records.into_app_err("missing Cargo target-info probes; a compiler wrapper may have hidden them")?;
    let platforms = read_platforms(&records)?;
    for unit in &graph.units {
        platform_context(&platforms, unit.platform.as_deref())?;
    }
    Ok((graph, platforms))
}

fn read_platforms(records: &str) -> Result<Platforms> {
    let mut host = None;
    let mut cfg = BTreeMap::new();
    for line in records.lines() {
        match serde_json::from_str(line).into_app_err("malformed Cargo target-info record")? {
            attest::PlatformProbe::Host(tuple) => {
                if host.as_ref().is_some_and(|host| *host != tuple) {
                    ohno::bail!("Cargo compiler identity probes disagree on the host tuple");
                }
                host = Some(tuple);
            }
            attest::PlatformProbe::Cfg { target, lines } => {
                cfg.insert(target, crate::audit::parse_probe_cfg(&lines)?);
            }
        }
    }
    let host = host.ok_or_else(|| ohno::app_err!("missing Cargo compiler host identity probe"))?;
    if !cfg.contains_key(&None) {
        ohno::bail!("missing Cargo host cfg probe; a compiler wrapper may have hidden it");
    }
    if cfg.len() > 2 {
        ohno::bail!("ordinary dependency checking supports at most one explicit Cargo build target");
    }
    Ok(cfg
        .into_iter()
        .map(|(key, cfg)| {
            let tuple = key
                .as_deref()
                .map_or(host.as_str(), |target| crate::edges::custom_target(target).unwrap_or(target))
                .to_owned();
            (key, PlatformContext { tuple, cfg })
        })
        .collect())
}

pub(super) fn ordinary_doctest_job(
    command: &mut Command,
    executable: &Path,
    captures: &Path,
    packages: &Packages<'_>,
    package: &str,
) -> Result<(Job, Platforms)> {
    doctest_job(ordinary_graph(command, executable, captures)?, packages, package)
}

/// Projects the doctest job of `package` from its probed ordinary graph.
fn doctest_job((graph, platforms): (Graph, Platforms), packages: &Packages<'_>, package: &str) -> Result<(Job, Platforms)> {
    Ok((project_doctest(graph, packages, package)?, platforms))
}

pub(crate) fn isolate_cargo_build(command: &mut Command, target: &Path) -> Result<()> {
    let build = target.join("build");
    let build_dir = dunce::simplified(&build)
        .to_str()
        .ok_or_else(|| ohno::app_err!("Cargo build directory path is not valid UTF-8: {build:?}"))?;
    let value = toml_edit::Value::from(build_dir);
    // Cargo can cache intermediates outside --target-dir unless both paths are pinned.
    command
        .arg("--target-dir")
        .arg(dunce::simplified(target))
        .arg("--config")
        .arg(format!("build.build-dir={value}"));
    Ok(())
}

pub(super) fn check(
    recipe: &Recipe<'_>,
    target: &Path,
    packages: &Packages<'_>,
    selected: &BTreeSet<String>,
    app: &Applicability<'_>,
    phase: Phase,
) -> Result<(CheckEvidence, Platforms)> {
    // #[gamma::skip(literal.str_to_xyzzy, reason = "the capture directory is private to this check's target directory and this same `captures` path is handed to the wrapper and read back below, so any nonempty name that Cargo itself does not use yields the same records", tag = "equivalent")]
    let captures = target.join("captures");
    fs::create_dir_all(&captures).into_app_err("cannot create compiler capture directory")?;
    let command = |mut command: Command| -> Result<Command> {
        isolate_cargo_build(&mut command, target)?;
        install_workspace_wrapper(&mut command, recipe.executable, &captures);
        Ok(command)
    };
    let (graph, platforms) = ordinary_graph(&mut command(recipe.command(phase))?, recipe.executable, &captures)?;
    let app = Applicability {
        platforms: Some(&platforms),
        ..*app
    };
    // #[gamma::skip(try.propagate_to_unwrap, reason = "`command` fails only in isolate_cargo_build, which depends solely on `target`; the identical call for the graph above already succeeded, so this one cannot fail", tag = "equivalent")]
    let messages = || run(command(recipe.command(phase))?.arg("--message-format=json"), "`cargo check`");
    let evidence = check_with(graph, &captures, packages, selected, &app, phase, messages)?;
    Ok((evidence, platforms))
}

/// Plans `graph`, then runs `cargo check` through `messages` and binds its compiler records from `captures`.
fn check_with(
    graph: Graph,
    captures: &Path,
    packages: &Packages<'_>,
    selected: &BTreeSet<String>,
    app: &Applicability<'_>,
    phase: Phase,
    messages: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<CheckEvidence> {
    let plan = Plan::parse(graph, packages, selected, phase)?;
    let messages = messages()?;
    let artifacts = artifacts(&messages)?;
    let (records, index) = compiler_records(&artifacts, captures)?;
    // Every compiler record binds to an artifact, so records imply artifacts.
    if plan.empty_plain && !artifacts.is_empty() {
        ohno::bail!("unexpected compiler records for empty Cargo plain plan");
    }
    bind(plan, records, &index, packages, app, selected, phase)
}

pub(super) fn artifacts(messages: &[u8]) -> Result<Vec<Artifact>> {
    let mut artifacts = Vec::new();
    for line in std::str::from_utf8(messages)
        .into_app_err("Cargo JSON output is not UTF-8")?
        .lines()
    {
        // Procedural macros can write text to Cargo's stdout alongside JSON messages.
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if message.get("reason").and_then(Value::as_str) == Some("compiler-artifact") {
            artifacts.push(serde_json::from_value(message).into_app_err("malformed Cargo artifact")?);
        }
    }
    Ok(artifacts)
}

pub(super) fn run(command: &mut Command, name: &str) -> Result<Vec<u8>> {
    let output = command.output().into_app_err(format!("could not run {name}"))?;
    if !output.status.success() {
        ohno::bail!(
            "{name} failed: {}",
            crate::evidence::failure_diagnostics(&output.stdout, &output.stderr)
        );
    }
    Ok(output.stdout)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
