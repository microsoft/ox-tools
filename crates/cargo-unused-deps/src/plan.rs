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

pub(super) struct Packages<'a> {
    pub metadata: &'a Metadata,
    pub ids: BTreeMap<String, String>,
    portable: bool,
}

impl<'a> Packages<'a> {
    pub(super) fn new(metadata: &'a Metadata, portable: bool) -> Result<Self> {
        let mut ids = BTreeMap::new();
        for package in &metadata.packages {
            let id = if let Some(source) = &package.source {
                if portable
                    && !source.repr.starts_with("registry+https://")
                    && !source.repr.starts_with("git+https://")
                    && !source.repr.starts_with("sparse+https://")
                {
                    ohno::bail!("unsupported non-portable source for package {}", package.name);
                }
                let authority = source
                    .repr
                    .split_once("://")
                    .map_or("", |(_, tail)| tail.split('/').next().unwrap_or(""));
                if authority.contains('@')
                    || portable
                        && source.repr.split_once('?').is_some_and(|(_, query)| {
                            !source.repr.starts_with("git+")
                                || query.split('#').next().is_some_and(|query| {
                                    query
                                        .split('&')
                                        .any(|parameter| !["rev=", "branch=", "tag="].iter().any(|key| parameter.starts_with(key)))
                                })
                        })
                {
                    ohno::bail!("package source URL contains non-portable user information or query parameters");
                }
                format!("{}#{}@{}", source.repr, package.name, package.version)
            } else {
                let path = match portable_path(metadata.workspace_root.as_std_path(), package.manifest_path.as_std_path()) {
                    Ok(path) => path,
                    Err(_) if !portable => package.manifest_path.to_string(),
                    Err(error) => {
                        return Err(error).into_app_err(format!("mutable path dependency {} is outside the workspace", package.name));
                    }
                };
                format!("path:{path}#{}@{}", package.name, package.version)
            };
            ids.insert(package.id.repr.clone(), id);
        }
        Ok(Self { metadata, ids, portable })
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
            match portable_path(self.metadata.workspace_root.as_std_path(), &source) {
                Ok(path) => Ok(format!("workspace:{path}")),
                Err(_) if !self.portable => source
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| ohno::app_err!("non-Unicode Cargo source path")),
                Err(error) => Err(error).into_app_err("Cargo target source is outside the portable workspace boundary"),
            }
        })?;
        Ok(Target {
            package: self.ids[id].clone(),
            kind: target.kind.clone(),
            name: target.name.clone(),
            source,
        })
    }

    pub(super) fn doctest_targets(&self, selected: &BTreeSet<String>) -> Result<BTreeSet<Target>> {
        let mut targets = BTreeSet::new();
        for package in self.metadata.workspace_packages() {
            let id = &package.id.repr;
            if !selected.contains(&self.ids[id]) {
                continue;
            }
            for target in package.targets.iter().filter(|target| target.doctest) {
                targets.insert(self.target(
                    id,
                    &CargoTarget {
                        name: target.name.clone(),
                        kind: target.kind.iter().map(ToString::to_string).collect(),
                        src_path: target.src_path.clone().into_std_path_buf(),
                        test: target.test,
                    },
                )?);
            }
        }
        Ok(targets)
    }
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bucket {
    pub job: Job,
    pub count: usize,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Harnesses {
    pub target: Target,
    pub count: usize,
}

#[derive(Debug, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckEvidence {
    pub phase: Phase,
    pub expected: Vec<Bucket>,
    pub harnesses: Vec<Harnesses>,
    pub observed: Vec<Observation>,
}

impl CheckEvidence {
    pub(super) fn validate(&self, app: &Applicability<'_>) -> Result<()> {
        if self.phase == Phase::Doctests || self.expected.is_empty() {
            ohno::bail!("missing or invalid check plan for {:?}", self.phase);
        }
        let mut counts = BTreeMap::new();
        let mut harnesses = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for (index, observation) in self.observed.iter().enumerate() {
            if observation.phase != self.phase
                || observation.id != format!("{index}")
                || !ids.insert(&observation.id)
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
        fields.push(field);
    }
    serde_json::to_string(&fields).into_app_err("cannot represent compile profile")
}

struct Plan {
    jobs: Vec<Job>,
    expected: Vec<Bucket>,
    harnesses: Vec<Harnesses>,
    harness_jobs: BTreeMap<Target, BTreeSet<Job>>,
}

impl Plan {
    fn parse(graph: Graph, packages: &Packages<'_>, selected: &BTreeSet<String>, phase: Phase) -> Result<Self> {
        if graph.version != 1 || graph.roots.is_empty() {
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
                    plan_profile: serde_json::to_string(&unit.profile).into_app_err("cannot represent complete planned profile")?,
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
                if producer.mode == "run-custom-build" {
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
        if phase == Phase::AllTargets {
            for index in graph.roots {
                let unit = graph.units.get(index).ok_or_else(|| ohno::app_err!("unknown Cargo root unit"))?;
                let target = &variants[index].target;
                if selected.contains(&target.package)
                    && !target.kind.iter().any(|kind| kind == "custom-build")
                    && requested_harness(packages.package(&unit.pkg_id)?, target, unit.target.test)?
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
        })
    }

    fn verify_published(&self, check: &CheckEvidence, native: &str) -> Result<()> {
        if self.expected != check.expected || self.harnesses != check.harnesses {
            ohno::bail!(
                "published {:?} plan differs from independent Cargo target/job coverage for {}",
                check.phase,
                native
            );
        }
        Ok(())
    }

    fn verify_harness_jobs(&self, observed: &[Observation]) -> Result<()> {
        for job in observed.iter().filter(|job| job.test_harness) {
            let target = &job.job.consumer.target;
            if self.harness_jobs.get(target).is_none_or(|buckets| !buckets.contains(&job.job)) {
                ohno::bail!("actual harness does not match the requested Cargo job bucket for {}", target.name);
            }
        }
        Ok(())
    }

    fn refine_harness_jobs(&mut self, app: &Applicability<'_>, mut load_roots: impl FnMut() -> Result<Self>) -> Result<()> {
        let mut roots = None;
        for (target, buckets) in &mut self.harness_jobs {
            if buckets.len() < 2 {
                continue;
            }
            let candidates: Vec<_> = buckets
                .iter()
                .filter(|job| app.membership(job, Role::Development).is_ok())
                .collect();
            if candidates.len() > 1 {
                let ordinary = if target.kind.iter().any(|kind| matches!(kind.as_str(), "test" | "example" | "bench")) {
                    Role::Development
                } else {
                    Role::Ordinary
                };
                if !candidates.iter().all(|job| app.membership(job, ordinary).is_ok()) {
                    continue;
                }
                let ambiguous = || {
                    ohno::app_err!(
                        "cannot assign requested harness to an unambiguous Cargo job bucket for {}",
                        target.name
                    )
                };
                if !panic_distinguishes(candidates.iter().copied()) {
                    return Err(ambiguous());
                }
                if roots.is_none() {
                    roots = Some(load_roots()?.harness_jobs);
                }
                let root_jobs = roots.as_ref().and_then(|roots| roots.get(target)).ok_or_else(ambiguous)?;
                let eligible: BTreeSet<_> = candidates.into_iter().filter(|job| root_jobs.contains(job)).cloned().collect();
                if eligible.len() != 1 {
                    return Err(ambiguous());
                }
                *buckets = eligible;
            }
        }
        Ok(())
    }
}

fn manifest_harness(package: &Package, target: &Target) -> Result<bool> {
    let document = crate::detect::read_manifest(package.manifest_path.as_std_path())?;
    Ok(target_option(&document, target, "harness") != Some(false))
}

fn requested_harness(package: &Package, target: &Target, tested: bool) -> Result<bool> {
    let document = crate::detect::read_manifest(package.manifest_path.as_std_path())?;
    let bench_default = !target.kind.iter().any(|kind| matches!(kind.as_str(), "example" | "test"));
    // --all-targets also selects benchmarks, even for test=false targets.
    let benched = target_option(&document, target, "bench").unwrap_or(bench_default);
    Ok((tested || benched) && target_option(&document, target, "harness") != Some(false))
}

fn target_option(document: &toml_edit::DocumentMut, target: &Target, key: &str) -> Option<bool> {
    for kind in ["bin", "example", "test", "bench"] {
        if target.kind.iter().any(|value| value == kind) {
            let explicit = document.get(kind)?.as_array_of_tables()?.iter().find(|table| {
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
    Ok(packages.target(&artifact.package_id, &artifact.target)? == variant.target
        && artifact.features == variant.features
        && profile(&artifact.profile)? == variant.profile)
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
    dunce::canonicalize(path).into_app_err("cannot resolve compiler artifact path")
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
    let matches_target = if let Some(platforms) = app.platforms {
        let platform = job.consumer.platform.as_deref();
        platform_context(platforms, platform)?;
        compiler_platform_matches(&observation.args, platform)?
    } else {
        let targets = attest::values(&observation.args, "--target")?;
        targets.as_slice() == job.consumer.platform.as_deref().into_iter().collect::<Vec<_>>().as_slice()
            && targets.iter().all(|target| *target == app.native)
    };
    if !matches_target {
        return Ok(false);
    }
    extern_matches(job, &observation.args, &observation.cwd, packages, artifacts)
}

fn compiler_platform_matches(args: &[String], expected: Option<&str>) -> Result<bool> {
    let targets = attest::values(args, "--target")?;
    Ok(targets.len() <= 1 && platform_key(targets.first().copied())? == platform_key(expected)?)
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
    let injected = slots.get("proc_macro").is_some_and(|slot| {
        slot.paths.is_empty()
            && slot.modifiers.is_empty()
            && job.consumer.target.kind.iter().any(|kind| kind == "proc-macro")
            && !job.edges.iter().any(|edge| edge.alias == "proc_macro")
    });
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
    if choices.len() < 2 || !panic_distinguishes(choices.iter().copied()) {
        return Ok(());
    }
    let strategy = match attest::panic_option(args) {
        Ok(Some(strategy)) => Some(strategy),
        Ok(None) => {
            // Every candidate already matched this invocation's compile kind.
            let cfg = if let (Some(platforms), Some(job)) = (app.platforms, choices.first()) {
                platform_context(platforms, job.consumer.platform.as_deref())?.cfg.as_slice()
            } else {
                app.cfg
            };
            default_unwind(cfg)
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
        let configured_harness = manifest_harness(packages.package(&artifact.package_id)?, &job.consumer.target)?;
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
    plan.verify_harness_jobs(&observed)?;
    let evidence = CheckEvidence {
        phase,
        expected: plan.expected,
        harnesses: plan.harnesses,
        observed,
    };
    evidence.validate(app)?;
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

fn compiler_records<'a>(
    artifacts: &'a [Artifact],
    captures: &Path,
    packages: &Packages<'_>,
    sources: Option<&crate::audit::SourceInventory>,
) -> Result<(Vec<CompilerRecord<'a>>, CompilerArtifacts<'a>)> {
    let mut index = CompilerArtifacts {
        by_output: index_artifacts(artifacts)?,
        modes: BTreeMap::new(),
    };
    let mut records = Vec::new();
    for entry in fs::read_dir(captures).into_app_err("cannot read compiler captures")? {
        let entry = entry.into_app_err("cannot enumerate compiler captures")?;
        let capture: Invocation = serde_json::from_slice(&fs::read(entry.path()).into_app_err("cannot read compiler capture")?)
            .into_app_err("cannot decode compiler capture")?;
        let artifact = bind_output(&capture, &index.by_output)?;
        if artifact.fresh
            || index
                .modes
                .insert(std::ptr::from_ref(artifact), attest::emit_mode(&capture.args))
                .is_some()
        {
            ohno::bail!("fresh or replayed compiler artifact for {}", artifact.target.name);
        }
        if let Some(sources) = sources {
            verify_compiler_input(&capture, artifact)?;
            let package = packages.package(&artifact.package_id)?;
            sources
                .audit(capture.dep_info.as_ref(), &capture.cwd, Some(&artifact.target.src_path), package)
                .into_app_err(format!("source evidence for compiler target {}", artifact.target.name))?;
        }
        records.push((entry.file_name(), capture, artifact));
    }
    if sources.is_some() {
        for artifact in artifacts {
            if !index.modes.contains_key(&std::ptr::from_ref(artifact)) {
                ohno::bail!("missing rustc compiler source evidence for {}", artifact.target.src_path.display());
            }
        }
    }
    Ok((records, index))
}

pub(super) fn audit_compiler_sources(
    artifacts: &[Artifact],
    captures: &Path,
    packages: &Packages<'_>,
    sources: &crate::audit::SourceInventory,
) -> Result<()> {
    compiler_records(artifacts, captures, packages, Some(sources))?;
    Ok(())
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

pub(super) fn doctest_job(graph: &[u8], packages: &Packages<'_>, package: &str) -> Result<Job> {
    let graph = serde_json::from_slice(graph).into_app_err("malformed Cargo doctest unit graph")?;
    project_doctest(graph, packages, package)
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
    let expected = match app.platforms {
        Some(platforms) => match job.consumer.platform.as_deref() {
            Some(target) => target,
            None => &platform_context(platforms, None)?.tuple,
        },
        None => app.native,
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
    pub locked: bool,
    pub split_debuginfo: Option<&'static str>,
}

impl Recipe<'_> {
    pub(super) fn for_strict_target(&self, target: &str) -> Result<Self> {
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command
            .args(["rustc", "-Z", "unstable-options", "--locked", "--manifest-path"])
            .arg(dunce::simplified(self.manifest));
        // Cargo's print-only command delegates to its selected rustc without compiling or requiring a target stdlib.
        let output = run(
            command.args(["--target", target, "--print", "split-debuginfo"]),
            "Cargo split debuginfo probe",
        )?;
        Ok(Self {
            split_debuginfo: Some(select_split_debuginfo(&output)?),
            ..*self
        })
    }

    pub(super) fn pin_profile(&self, command: &mut Command) {
        if let Some(mode) = self.split_debuginfo {
            for profile in ["dev", "test"] {
                for scope in ["", "build-override."] {
                    command
                        .arg("--config")
                        .arg(format!("profile.{profile}.{scope}split-debuginfo=\"{mode}\""));
                }
            }
        }
    }

    fn command(&self, phase: Phase) -> Command {
        self.check_command(if phase == Phase::AllTargets { &["--all-targets"] } else { &[] })
    }

    fn check_command(&self, targets: &[&str]) -> Command {
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command
            .arg("check")
            .arg("--manifest-path")
            .arg(dunce::simplified(self.manifest))
            .args(self.selectors)
            .args(targets);
        if self.locked {
            command.arg("--locked");
        }
        command.arg("--all-features");
        self.pin_profile(&mut command);
        command
    }

    pub(super) fn verify(
        &self,
        check: &CheckEvidence,
        packages: &Packages<'_>,
        selected: &BTreeSet<String>,
        host: &Applicability<'_>,
        leg: &Applicability<'_>,
    ) -> Result<()> {
        let read_graph = |mut command: Command| -> Result<Graph> {
            if host.native != leg.native {
                command.args(["--target", leg.native]);
            }
            let mut graph = unit_graph(&mut command)?;
            project_native(&mut graph, packages, host, leg)?;
            Ok(graph)
        };
        let graph = read_graph(self.command(check.phase))?;
        let mut plan = Plan::parse(graph, packages, selected, check.phase)?;
        plan.verify_published(check, leg.native)?;
        plan.refine_harness_jobs(leg, || {
            let graph = read_graph(self.check_command(&["--tests", "--benches"]))?;
            Plan::parse(graph, packages, selected, check.phase)
        })?;
        plan.verify_harness_jobs(&check.observed)
    }

    pub(super) fn verify_doctest(
        &self,
        job: &Job,
        packages: &Packages<'_>,
        host: &Applicability<'_>,
        leg: &Applicability<'_>,
    ) -> Result<()> {
        let package = &job.consumer.target.package;
        let (id, _) = packages
            .ids
            .iter()
            .find(|(_, id)| *id == package)
            .ok_or_else(|| ohno::app_err!("no resolved package for selected doctest job"))?;
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command
            .args(["test", "--doc", "--all-features", "--locked", "--manifest-path"])
            .arg(dunce::simplified(self.manifest))
            .arg("--package")
            .arg(id);
        if host.native != leg.native {
            command.args(["--target", leg.native]);
        }
        self.pin_profile(&mut command);
        let mut graph = unit_graph(&mut command)?;
        project_native(&mut graph, packages, host, leg)?;
        if project_doctest(graph, packages, package)? != *job {
            ohno::bail!(
                "published doctest job differs from independent Cargo plan for {} on {}",
                job.consumer.target.name,
                leg.native
            );
        }
        Ok(())
    }
}

fn select_split_debuginfo(output: &[u8]) -> Result<&'static str> {
    let response = std::str::from_utf8(output).into_app_err("rustc split debuginfo capabilities are not UTF-8")?;
    ["off", "packed", "unpacked"]
        .into_iter()
        .find(|mode| response.lines().any(|line| line == *mode))
        .ok_or_else(|| ohno::app_err!("rustc did not report a usable split debuginfo mode for the leg target"))
}

fn project_native(graph: &mut Graph, packages: &Packages<'_>, host: &Applicability<'_>, leg: &Applicability<'_>) -> Result<()> {
    if host.native == leg.native {
        return Ok(());
    }
    // Cargo's explicit target lets the verifier plan a foreign leg without
    // compiling. It still resolves host jobs on this machine, so don't treat
    // that graph as native if changing hosts could change those edges.
    for unit in &mut graph.units {
        match unit.platform.take() {
            Some(target) if target == leg.native => {}
            Some(target) => ohno::bail!("unexpected Cargo platform {target} while planning {}", leg.native),
            None => {
                let package = packages.package(&unit.pkg_id)?;
                let kind = if unit.target.kind.iter().any(|kind| kind == "custom-build") {
                    cargo_metadata::DependencyKind::Build
                } else {
                    cargo_metadata::DependencyKind::Normal
                };
                for dep in package.dependencies.iter().filter(|dependency| dependency.kind == kind) {
                    if dep
                        .target
                        .as_ref()
                        .is_some_and(|predicate| predicate.matches(host.native, host.cfg) != predicate.matches(leg.native, leg.cfg))
                    {
                        ohno::bail!(
                            "cannot reconstruct native host jobs for {}: platform-dependent edge {} in {}",
                            leg.native,
                            dep.name,
                            package.name
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn unit_graph(command: &mut Command) -> Result<Graph> {
    let graph = run(command.args(["-Z", "unstable-options", "--unit-graph"]), "Cargo check unit graph")?;
    serde_json::from_slice(&graph).into_app_err("malformed Cargo unit graph")
}

fn install_workspace_wrapper(command: &mut Command, captures: &Path, ordinary: bool) -> Result<()> {
    let executable = std::env::current_exe().into_app_err("cannot resolve checker executable")?;
    command
        .env("RUSTC_WORKSPACE_WRAPPER", executable)
        .env(crate::evidence::WRAPPER_VAR, "1")
        .env(attest::CAPTURE_VAR, captures);
    if ordinary {
        let inner = std::env::var_os("RUSTC_WORKSPACE_WRAPPER")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER").filter(|value| !value.is_empty()));
        if let Some(inner) = inner {
            command.env(crate::evidence::INNER_WRAPPER_VAR, inner);
        }
    }
    Ok(())
}

pub(super) fn install_source_wrapper(command: &mut Command, captures: &Path) -> Result<()> {
    let executable = std::env::current_exe().into_app_err("cannot resolve checker executable")?;
    // Cargo's workspace wrapper excludes path packages outside its member set.
    command
        .env("RUSTC_WRAPPER", executable)
        .env(crate::evidence::WRAPPER_VAR, "1")
        .env(attest::CAPTURE_VAR, captures)
        .env(attest::SOURCE_PROBE_VAR, "1");
    Ok(())
}

fn ordinary_graph(command: &mut Command, captures: &Path) -> Result<(Graph, Platforms)> {
    let probes = tempfile::tempdir_in(captures).into_app_err("cannot create Cargo platform probe scope")?;
    let log = probes.path().join("platforms.jsonl");
    install_workspace_wrapper(command, captures, true)?;
    let graph = unit_graph(command.env("CARGO_CACHE_RUSTC_INFO", "0").env(attest::PLATFORM_PROBE_VAR, &log))?;
    let records = fs::read_to_string(log).into_app_err("missing Cargo target-info probes; a compiler wrapper may have hidden them")?;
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
    captures: &Path,
    packages: &Packages<'_>,
    package: &str,
) -> Result<(Job, Platforms)> {
    let (graph, platforms) = ordinary_graph(command, captures)?;
    Ok((project_doctest(graph, packages, package)?, platforms))
}

pub(super) fn check(
    recipe: &Recipe<'_>,
    target: &Path,
    packages: &Packages<'_>,
    selected: &BTreeSet<String>,
    app: &Applicability<'_>,
    phase: Phase,
    sources: Option<&crate::audit::SourceInventory>,
) -> Result<(CheckEvidence, Option<Platforms>)> {
    let captures = target.join("captures");
    fs::create_dir_all(&captures).into_app_err("cannot create compiler capture directory")?;
    let command = |mut command: Command| -> Result<Command> {
        command.arg("--target-dir").arg(dunce::simplified(target));
        if sources.is_some() {
            install_source_wrapper(&mut command, &captures)?;
        } else {
            install_workspace_wrapper(&mut command, &captures, !recipe.locked)?;
        }
        Ok(command)
    };
    let (graph, platforms) = if recipe.locked {
        (unit_graph(&mut command(recipe.command(phase))?)?, None)
    } else {
        let (graph, platforms) = ordinary_graph(&mut command(recipe.command(phase))?, &captures)?;
        (graph, Some(platforms))
    };
    let mut plan = Plan::parse(graph, packages, selected, phase)?;
    if recipe.locked {
        plan.refine_harness_jobs(app, || {
            let graph = unit_graph(&mut command(recipe.check_command(&["--tests", "--benches"]))?)?;
            Plan::parse(graph, packages, selected, phase)
        })?;
    }
    let messages = run(command(recipe.command(phase))?.arg("--message-format=json"), "`cargo check`")?;
    let app = Applicability {
        platforms: platforms.as_ref(),
        ..*app
    };
    let artifacts = artifacts(&messages)?;
    let (records, index) = compiler_records(&artifacts, &captures, packages, sources)?;
    let evidence = bind(plan, records, &index, packages, &app, selected, phase)?;
    Ok((evidence, platforms))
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
    let strict = command
        .get_envs()
        .any(|(key, value)| key == attest::SOURCE_PROBE_VAR && value.is_some());
    let output = command.output().into_app_err(format!("could not run {name}"))?;
    if !output.status.success() {
        if strict
            && (String::from_utf8_lossy(&output.stderr).contains(attest::ENVIRONMENT_REJECTED)
                || String::from_utf8_lossy(&output.stdout).contains(attest::ENVIRONMENT_REJECTED))
        {
            ohno::bail!("{name} failed: {}", attest::ENVIRONMENT_REJECTED);
        }
        ohno::bail!(
            "{name} failed: {}",
            crate::evidence::failure_diagnostics(&output.stdout, &output.stderr)
        );
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edges::{Declaration, Kind, Resolution};

    const NATIVE: &str = "aarch64-pc-windows-msvc";

    #[test]
    fn artifact_stream_distinguishes_text_diagnostics_and_artifacts() {
        let messages = br#"macro stdout
{"reason":"compiler-message","message":{"message":"a warning"}}
{"reason":"compiler-artifact","package_id":"fixture","manifest_path":"Cargo.toml","target":{"kind":["lib"],"name":"fixture","src_path":"src/lib.rs","test":false},"profile":{"test":false},"features":[],"filenames":["libfixture.rmeta"],"fresh":false}
{"reason":"compiler-artifact" is just text
{"reason":["compiler-artifact"]}
{"nested":{"reason":"compiler-artifact"}}
"#;
        let parsed = artifacts(messages).unwrap();
        let [artifact] = parsed.as_slice() else {
            panic!("expected exactly the fixture artifact");
        };
        assert_eq!(artifact.package_id, "fixture");
        assert_eq!(artifact.filenames, [PathBuf::from("libfixture.rmeta")]);
        let invalid = artifacts(br#"{"reason":"compiler-artifact","package_id":false}"#);
        assert!(invalid.err().unwrap().to_string().contains("malformed Cargo artifact"));
    }

    #[test]
    fn compiler_platform_probes_keep_final_cfg_and_reject_mismatched_unit_kind() {
        let probes = [
            attest::PlatformProbe::Host(NATIVE.into()),
            attest::PlatformProbe::Cfg {
                target: None,
                lines: vec!["host_only".into()],
            },
            attest::PlatformProbe::Cfg {
                target: Some(NATIVE.into()),
                lines: vec!["initial_target".into()],
            },
            attest::PlatformProbe::Cfg {
                target: Some(NATIVE.into()),
                lines: vec!["final_target".into()],
            },
        ];
        let log = probes
            .iter()
            .map(|probe| serde_json::to_string(probe).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let platforms = read_platforms(&log).unwrap();
        assert_eq!(
            platform_context(&platforms, None).unwrap().cfg,
            ["host_only".parse::<cargo_platform::Cfg>().unwrap()]
        );
        assert_eq!(
            platform_context(&platforms, Some(NATIVE)).unwrap().cfg,
            ["final_target".parse::<cargo_platform::Cfg>().unwrap()]
        );
        assert!(platform_context(&platforms, Some("x86_64-unknown-linux-gnu")).is_err());
        assert!(!compiler_platform_matches(&[format!("--target={NATIVE}")], None).unwrap());
        assert!(!compiler_platform_matches(&[], Some(NATIVE)).unwrap());
        assert!(compiler_platform_matches(&[format!("--target={NATIVE}")], Some(NATIVE)).unwrap());
    }

    #[test]
    fn custom_target_probes_use_the_stem_of_the_final_json_component() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        for (name, tuple) in [("target.JSON", "target"), ("target.preview.json", "target.preview")] {
            let path = fixture.path().join(name);
            fs::write(&path, "{}").unwrap();
            let target = platform_key(path.to_str()).unwrap();
            let probes = [
                attest::PlatformProbe::Host(NATIVE.into()),
                attest::PlatformProbe::Cfg {
                    target: None,
                    lines: vec!["host_only".into()],
                },
                attest::PlatformProbe::Cfg {
                    target,
                    lines: vec!["custom_only".into()],
                },
            ];
            let log = probes
                .iter()
                .map(|probe| serde_json::to_string(probe).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            let platforms = read_platforms(&log).unwrap();
            let context = platform_context(&platforms, path.to_str()).unwrap();
            assert_eq!(context.tuple, tuple);
            assert_eq!(context.cfg, ["custom_only".parse::<cargo_platform::Cfg>().unwrap()]);
            fs::remove_file(&path).unwrap();
            assert!(
                platform_context(&platforms, path.to_str())
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("cannot resolve")
            );
        }
        for target in [".json", NATIVE] {
            assert_eq!(platform_key(Some(target)).unwrap().as_deref(), Some(target));
        }
        assert!(platform_key(Some("")).unwrap_err().to_string().contains("empty Cargo target"));
    }

    #[test]
    fn portable_paths_normalize_native_separators_without_confusing_unix_file_names() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = fixture.path();
        #[cfg(windows)]
        let nested = root.join(r"src\lib.rs");
        #[cfg(not(windows))]
        let nested = root.join("src").join("lib.rs");
        fs::create_dir(root.join("src")).unwrap();
        fs::write(&nested, "").unwrap();
        assert_eq!(portable_path(root, &nested).unwrap(), "src/lib.rs");
        #[cfg(unix)]
        {
            let literal = root.join(r"src\lib.rs");
            fs::write(&literal, "").unwrap();
            assert!(portable_path(root, &literal).unwrap_err().to_string().contains("non-portable"));
            use std::os::unix::ffi::OsStrExt as _;
            let non_unicode = root.join(std::ffi::OsStr::from_bytes(b"nonunicode-\xff"));
            fs::write(&non_unicode, "").unwrap();
            assert!(portable_path(root, &non_unicode).unwrap_err().to_string().contains("non-Unicode"));
        }
        assert!(
            portable_path(root, &root.join("..").join("elsewhere"))
                .unwrap_err()
                .to_string()
                .contains("cannot be represented")
        );
    }

    #[test]
    fn emitted_kind_disambiguates_only_check_and_build_jobs() {
        for (args, check, build) in [
            (&["--emit=dep-info,metadata"][..], true, false),
            (&["--emit", "dep-info,metadata", "--emit=link=some.rmeta"], false, true),
            (&["--emit=metadata,unknown"], true, true),
            (&["--emit=metadata,link="], true, true),
            (&["--emit"], true, true),
            (&[], true, true),
        ] {
            let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            let mode = attest::emit_mode(&args);
            assert_eq!(mode_matches("check", mode), check, "{args:?}");
            assert_eq!(mode_matches("build", mode), build, "{args:?}");
            assert!(mode_matches("test", mode) && mode_matches("doctest", mode), "{args:?}");
        }
    }

    fn write_extern_fixture(root: &Path) -> PathBuf {
        let manifest = root.join("Cargo.toml");
        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir_all(root.join("helper").join("src")).unwrap();
        fs::write(
            &manifest,
            "[workspace]\n[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nhelper = { path = \"helper\" }\n",
        )
        .unwrap();
        fs::write(
            root.join("helper").join("Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("helper").join("src").join("lib.rs"), "pub fn example() {}\n").unwrap();
        fs::write(root.join("src").join("lib.rs"), "pub fn example() { helper::example(); }\n").unwrap();
        manifest
    }

    fn capture_fixture_compilation(command: &mut Command, root: &Path) -> (Invocation, Vec<Artifact>) {
        let wrapper_source = root.join("wrapper.rs");
        let wrapper = root.join(format!("wrapper{}", std::env::consts::EXE_SUFFIX));
        fs::write(
            &wrapper_source,
            r#"use std::io::Write as _;

fn main() {
    let mut args = std::env::args().skip(1);
    let rustc = args.next().unwrap();
    let args: Vec<_> = args.collect();
    let output = std::process::Command::new(rustc).args(&args).output().unwrap();
    if args.windows(2).any(|pair| pair == ["--crate-name", "app"]) {
        std::fs::write("fixture-argv", args.join("\0")).unwrap();
        std::fs::write("fixture-diagnostics", &output.stderr).unwrap();
    }
    std::io::stdout().write_all(&output.stdout).unwrap();
    std::io::stderr().write_all(&output.stderr).unwrap();
    std::process::exit(output.status.code().unwrap_or(1));
}"#,
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        run(Command::new(rustc).arg(wrapper_source).arg("-o").arg(&wrapper), "fixture wrapper").unwrap();
        let cargo_output = run(command.env("RUSTC_WRAPPER", wrapper), "fixture rustc with repeated externs").unwrap();
        let diagnostics = attest::diagnostic_stream(&fs::read(root.join("fixture-diagnostics")).unwrap()).unwrap();
        let capture = Invocation {
            args: fs::read_to_string(root.join("fixture-argv"))
                .unwrap()
                .split('\0')
                .map(str::to_owned)
                .collect(),
            cwd: root.to_owned(),
            manifest_dir: root.to_owned(),
            outputs: diagnostics.artifacts,
            unused: diagnostics.unused,
            dep_info: None,
        };
        (capture, artifacts(&cargo_output).unwrap())
    }

    fn assert_missing_artifact_is_rejected(capture: &Invocation) {
        let missing = artifacts(b"{not an artifact}\n").unwrap();
        let index = index_artifacts(&missing).unwrap();
        let error = bind_output(capture, &index).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("cannot bind distinct compiler output to a Cargo artifact")
        );
    }

    #[test]
    fn executable_copy_binding_requires_a_single_cargo_artifact_identity() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = fixture.path();
        let output = |name| root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        let copy = output("compiler-output");
        let first = output("first");
        let second = output("second");
        fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        fs::copy(&copy, &first).unwrap();
        fs::copy(&copy, &second).unwrap();
        let capture: Invocation = serde_json::from_value(serde_json::json!({
            "manifest_dir": root, "cwd": root, "args": [], "outputs": [copy, first], "unused": [], "dep_info": null
        }))
        .unwrap();
        let artifact = |name, filenames: &[&PathBuf]| {
            serde_json::json!({
                "reason": "compiler-artifact", "package_id": name, "manifest_path": root.join("Cargo.toml"),
                "target": {"kind": ["bin"], "name": name, "src_path": root.join("main.rs"), "test": false},
                "profile": {"test": false}, "features": [], "filenames": filenames, "fresh": false
            })
        };
        let together = artifacts(artifact("fixture", &[&first, &second]).to_string().as_bytes()).unwrap();
        let index = index_artifacts(&together).unwrap();
        assert!(std::ptr::eq(
            std::ptr::from_ref(bind_output(&capture, &index).unwrap()),
            std::ptr::from_ref(&together[0])
        ));
        let split = format!("{}\n{}\n", artifact("fixture", &[&first]), artifact("other", &[&second]));
        let separate = artifacts(split.as_bytes()).unwrap();
        let index = index_artifacts(&separate).unwrap();
        let error = bind_output(&capture, &index).err().unwrap();
        assert!(error.to_string().contains("cannot bind distinct compiler output"), "{error}");
        fs::remove_file(second).unwrap();
        let error = bind_output(&capture, &index).err().unwrap();
        assert!(error.to_string().contains("cannot read Cargo executable"), "{error}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "builds a Cargo fixture and observes the real compiler invocation")]
    fn repeated_externs_bind_only_to_one_cargo_artifact_record() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = fixture.path();
        let manifest = write_extern_fixture(root);
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let command = |subcommand| {
            let mut command = Command::new(&cargo);
            command
                .current_dir(root)
                .args([subcommand, "--lib", "--offline"])
                .arg("--target-dir")
                .arg(root.join("target"))
                .env_remove("CARGO_BUILD_TARGET")
                .env_remove("RUSTC_WRAPPER")
                .env_remove("RUSTC_WORKSPACE_WRAPPER");
            command
        };
        let metadata = cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec().unwrap();
        let packages = Packages::new(&metadata, false).unwrap();
        let owner = &packages.ids[&metadata.root_package().unwrap().id.repr];
        let selected = BTreeSet::from([owner.clone()]);
        let graph = unit_graph(command("build").env("RUSTC_BOOTSTRAP", "1")).unwrap();
        let plan = Plan::parse(graph, &packages, &selected, Phase::Plain).unwrap();
        let [job] = plan.jobs.as_slice() else {
            panic!("expected one planned fixture job");
        };

        let messages = run(command("build").arg("--message-format=json"), "fixture build").unwrap();
        let initial_artifacts = artifacts(&messages).unwrap();
        let producer = initial_artifacts.iter().find(|artifact| artifact.target.name == "helper").unwrap();
        let output = |extension| {
            producer
                .filenames
                .iter()
                .find(|path| path.extension().is_some_and(|ext| ext == extension))
                .unwrap_or_else(|| panic!("Cargo did not report helper {extension}: {:?}", producer.filenames))
        };
        let rlib = output("rlib");
        let rmeta = output("rmeta");
        let extern_arg = |path: &Path| format!("--extern=helper={}", path.display());

        let (observation, compiled) = capture_fixture_compilation(
            command("rustc")
                .arg("--message-format=json")
                .args(["--", &extern_arg(rlib), &extern_arg(rmeta)]),
            root,
        );
        assert_missing_artifact_is_rejected(&observation);
        let raw_externs = attest::values(&observation.args, "--extern").unwrap();
        for path in [rlib, rmeta] {
            assert!(
                raw_externs.contains(&format!("helper={}", path.display()).as_str()),
                "{raw_externs:?}"
            );
        }
        let by_output = index_artifacts(&compiled).unwrap();
        let consumer = bind_output(&observation, &by_output).unwrap();
        let index = CompilerArtifacts {
            by_output,
            modes: BTreeMap::from([(std::ptr::from_ref(consumer), attest::emit_mode(&observation.args))]),
        };
        verify_compiler_input(&observation, consumer).unwrap();
        let app = Applicability {
            declarations: &[],
            resolve: &[],
            native: NATIVE,
            cfg: &[],
            platforms: None,
        };
        assert!(job_matches(job, consumer, &observation, &packages, &index, &app).unwrap());
        assert_extern_artifact_binding(job, root, &packages, &index, &messages, [rlib, rmeta]);

        #[cfg(any(unix, windows))]
        {
            let captures = root.join("captures");
            fs::create_dir(&captures).unwrap();
            #[cfg(unix)]
            let filename = {
                use std::os::unix::ffi::OsStringExt as _;
                OsString::from_vec(b"rustc-\xff".to_vec())
            };
            #[cfg(windows)]
            let filename = {
                use std::os::windows::ffi::OsStringExt as _;
                OsString::from_wide(&[u16::from(b'r'), 0xd800])
            };
            fs::write(captures.join(filename), serde_json::to_vec(&observation).unwrap()).unwrap();
            let (records, index) = compiler_records(&compiled, &captures, &packages, None).unwrap();
            let error = bind(plan, records, &index, &packages, &app, &selected, Phase::Plain).err().unwrap();
            assert!(error.to_string().contains("invalid compiler invocation token"), "{error}");
        }
    }

    fn assert_extern_artifact_binding(
        job: &Job,
        root: &Path,
        packages: &Packages,
        index: &CompilerArtifacts<'_>,
        messages: &[u8],
        [rlib, rmeta]: [&PathBuf; 2],
    ) {
        let extern_arg = |path: &Path| format!("--extern=helper={}", path.display());
        let single = [extern_arg(rlib)];
        let repeat = [extern_arg(rlib), extern_arg(rlib)];
        assert_eq!(attest::externs(&single).unwrap(), attest::externs(&repeat).unwrap());
        let reversed = [extern_arg(rmeta), extern_arg(rlib)];
        for args in [&single[..], &repeat, &reversed] {
            assert!(extern_matches(job, args, root, packages, index).unwrap());
        }
        assert!(!extern_matches(job, &["--extern=helper".into()], root, packages, index).unwrap());
        let forced = [extern_arg(rlib), "--extern=force:helper".into()];
        assert!(!extern_matches(job, &forced, root, packages, index).unwrap());
        let unindexed = root.join("unindexed.rmeta");
        fs::copy(rmeta, &unindexed).unwrap();
        let missing = [extern_arg(rlib), extern_arg(&unindexed)];
        assert!(!extern_matches(job, &missing, root, packages, index).unwrap());

        let mut split_artifacts = artifacts(messages).unwrap();
        let mut other = artifacts(messages)
            .unwrap()
            .into_iter()
            .find(|artifact| artifact.target.name == "helper")
            .unwrap();
        let producer = split_artifacts
            .iter_mut()
            .find(|artifact| artifact.target.name == "helper")
            .unwrap();
        producer.filenames.retain(|path| path != rmeta);
        other.filenames.retain(|path| path == rmeta);
        split_artifacts.push(other);
        let split = CompilerArtifacts {
            by_output: index_artifacts(&split_artifacts).unwrap(),
            modes: BTreeMap::new(),
        };
        for path in [rlib, rmeta] {
            assert!(extern_matches(job, &[extern_arg(path)], root, packages, &split).unwrap());
        }
        assert!(!extern_matches(job, &reversed, root, packages, &split).unwrap());
    }

    fn published_plan_fixture() -> (Plan, CheckEvidence) {
        let job = |kind: &str, source: &str| Job {
            consumer: Variant {
                target: Target {
                    package: "app".into(),
                    kind: vec![kind.into()],
                    name: "app".into(),
                    source: source.into(),
                },
                mode: "check".into(),
                features: BTreeSet::new(),
                profile: String::new(),
                plan_profile: String::new(),
                platform: None,
            },
            edges: Vec::new(),
        };
        let bin = job("bin", "src/main.rs");
        let lib = job("lib", "src/lib.rs");
        let expected = || {
            vec![
                Bucket {
                    job: bin.clone(),
                    count: 1,
                },
                Bucket {
                    job: lib.clone(),
                    count: 1,
                },
            ]
        };
        let harnesses = || {
            vec![Harnesses {
                target: lib.consumer.target.clone(),
                count: 1,
            }]
        };
        let observation = |id: &str, job: &Job, test_harness| Observation {
            id: id.into(),
            phase: Phase::AllTargets,
            job: job.clone(),
            test_harness,
            test_compilation: test_harness,
            lint_unused: BTreeSet::new(),
            slots: Vec::new(),
        };
        let plan = Plan {
            jobs: vec![bin.clone(), lib.clone()],
            expected: expected(),
            harnesses: harnesses(),
            harness_jobs: BTreeMap::from([(lib.consumer.target.clone(), BTreeSet::from([lib.clone()]))]),
        };
        let check = CheckEvidence {
            phase: Phase::AllTargets,
            expected: expected(),
            harnesses: harnesses(),
            observed: vec![observation("0", &bin, false), observation("1", &lib, true)],
        };
        (plan, check)
    }

    #[test]
    fn published_observation_rejects_contradictory_roles_and_noncanonical_sets() {
        let (_, check) = published_plan_fixture();
        let wire = serde_json::to_value(&check.observed[0]).unwrap();
        let app = Applicability {
            declarations: &[],
            resolve: &[],
            native: NATIVE,
            cfg: &[],
            platforms: None,
        };
        for (kind, phase, harness, compilation, expected) in [
            ("bin", "all-targets", true, false, "is not a test compilation"),
            ("custom-build", "all-targets", false, true, "is not a test consumer"),
            ("example", "plain", false, false, "reported in plain phase"),
        ] {
            let mut record = wire.clone();
            record["job"]["consumer"]["target"]["kind"] = serde_json::json!([kind]);
            record["phase"] = phase.into();
            record["test_harness"] = harness.into();
            record["test_compilation"] = compilation.into();
            let decoded = serde_json::from_value(record).unwrap();
            let error = app.validate(&decoded).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        for names in [["z", "a"], ["a", "a"]] {
            let mut record = wire.clone();
            record["lint_unused"] = serde_json::json!(names);
            let error = serde_json::from_value::<Observation>(record).unwrap_err();
            assert!(error.to_string().contains("expected a strictly ordered set"), "{names:?}: {error}");
        }
    }

    #[test]
    fn independent_plan_rejects_self_consistent_target_omission() {
        let (plan, mut check) = published_plan_fixture();
        let app = Applicability {
            declarations: &[],
            resolve: &[],
            native: NATIVE,
            cfg: &[],
            platforms: None,
        };
        check.validate(&app).unwrap();
        plan.verify_published(&check, NATIVE).unwrap();

        assert_eq!(check.expected.remove(0).job.consumer.target.kind, ["bin"]);
        assert!(!check.observed.remove(0).test_harness);
        check.observed[0].id = "0".into();
        check.validate(&app).unwrap();

        let error = plan.verify_published(&check, NATIVE).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "published AllTargets plan differs from independent Cargo target/job coverage for {NATIVE}"
            )),
            "{error}"
        );
    }

    #[test]
    fn panic_only_narrows_to_observable_complete_jobs() {
        let (plan, _) = published_plan_fixture();
        let mut abort = plan.jobs[1].clone();
        abort.consumer.plan_profile = r#"{"panic":"abort"}"#.into();
        let mut unwind = abort.clone();
        unwind.consumer.plan_profile = r#"{"panic":"unwind"}"#.into();
        let mut other_unwind = unwind.clone();
        other_unwind.consumer.plan_profile = r#"{"panic":"unwind","lto":"thin"}"#.into();
        let mut unknown = unwind.clone();
        unknown.consumer.plan_profile = r#"{"panic":"immediate-abort"}"#.into();
        let cfg = |value: &str| format!("panic=\"{value}\"").parse::<cargo_platform::Cfg>().unwrap();
        let unwind_cfg = [cfg("unwind")];
        let app = Applicability {
            declarations: &[],
            resolve: &[],
            native: NATIVE,
            cfg: &unwind_cfg,
            platforms: None,
        };

        for (cfg, expected) in [
            (&[][..], BTreeSet::from([&abort, &unwind])),
            (&[cfg("abort")], BTreeSet::from([&abort, &unwind])),
            (&[cfg("unwind"), cfg("abort")], BTreeSet::from([&abort, &unwind])),
            (&[cfg("unwind"), cfg("unwind")], BTreeSet::from([&abort, &unwind])),
            (&unwind_cfg, BTreeSet::from([&unwind])),
        ] {
            let mut choices = BTreeSet::from([&abort, &unwind]);
            narrow_panic_matches(&mut choices, &[], &Applicability { cfg, ..app }).unwrap();
            assert_eq!(choices, expected, "{cfg:?}");
        }

        for (input, args, expected) in [
            (BTreeSet::from([&abort, &unwind]), vec!["-Cpanic=abort"], BTreeSet::from([&abort])),
            (
                BTreeSet::from([&abort, &unwind]),
                vec!["-Cpanic=abort", "-Cpanic=unwind"],
                BTreeSet::from([&abort, &unwind]),
            ),
            (
                BTreeSet::from([&abort, &unwind, &other_unwind]),
                vec!["-Cpanic=unwind"],
                BTreeSet::from([&unwind, &other_unwind]),
            ),
            (
                BTreeSet::from([&abort, &unwind, &unknown]),
                vec!["-Cpanic=abort"],
                BTreeSet::from([&abort, &unwind, &unknown]),
            ),
            (BTreeSet::from([&abort]), vec!["-Cpanic=unwind"], BTreeSet::from([&abort])),
        ] {
            let mut choices = input;
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            narrow_panic_matches(&mut choices, &args, &app).unwrap();
            assert_eq!(choices, expected, "{args:?}");
        }

        let platforms = BTreeMap::from([(
            None,
            PlatformContext {
                tuple: NATIVE.into(),
                cfg: vec![cfg("abort")],
            },
        )]);
        let mut choices = BTreeSet::from([&abort, &unwind]);
        narrow_panic_matches(
            &mut choices,
            &[],
            &Applicability {
                platforms: Some(&platforms),
                ..app
            },
        )
        .unwrap();
        assert_eq!(choices, BTreeSet::from([&abort, &unwind]));
    }

    #[test]
    fn ambiguous_harness_needs_one_exact_test_or_bench_root() {
        let (plan, _) = published_plan_fixture();
        let mut abort = plan.jobs[1].clone();
        abort.consumer.plan_profile = r#"{"panic":"abort"}"#.into();
        let mut unwind = abort.clone();
        unwind.consumer.plan_profile = r#"{"panic":"unwind"}"#.into();
        let mut different_unwind = unwind.clone();
        different_unwind.consumer.plan_profile = r#"{"panic":"unwind","lto":"thin"}"#.into();
        let target = &abort.consumer.target;
        let app = Applicability {
            declarations: &[],
            resolve: &[],
            native: NATIVE,
            cfg: &[],
            platforms: None,
        };
        let plan_with_harnesses = |jobs| {
            let (mut plan, _) = published_plan_fixture();
            plan.harness_jobs.insert(target.clone(), jobs);
            plan
        };
        let choices = BTreeSet::from([abort.clone(), unwind.clone()]);
        let mut plan = plan_with_harnesses(choices.clone());
        plan.refine_harness_jobs(&app, || Ok(plan_with_harnesses(BTreeSet::from([abort.clone()]))))
            .unwrap();
        assert_eq!(plan.harness_jobs[target], BTreeSet::from([abort.clone()]));
        assert_eq!(plan.harnesses[0].count, 1);

        for roots in [choices.clone(), BTreeSet::from([different_unwind.clone()])] {
            let error = plan_with_harnesses(choices.clone())
                .refine_harness_jobs(&app, || Ok(plan_with_harnesses(roots.clone())))
                .unwrap_err();
            assert!(error.to_string().contains("unambiguous Cargo job bucket"), "{error}");
        }
        let error = plan_with_harnesses(BTreeSet::from([unwind, different_unwind]))
            .refine_harness_jobs(&app, || panic!("unrelated ambiguity must not query a second graph"))
            .unwrap_err();
        assert!(error.to_string().contains("unambiguous Cargo job bucket"), "{error}");
    }

    #[test]
    fn independent_plan_rejects_changed_harness_declaration() {
        let (plan, mut check) = published_plan_fixture();
        plan.verify_published(&check, NATIVE).unwrap();

        check.harnesses[0].count = 2;
        let error = plan.verify_published(&check, NATIVE).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "published AllTargets plan differs from independent Cargo target/job coverage for {NATIVE}"
            )),
            "{error}"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "queries Cargo metadata, compiler target capabilities, and unit graphs")]
    fn foreign_plan_pins_leg_target_capability_and_checks_complete_build_profile() {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let version = run(Command::new(&cargo).arg("--version"), "Cargo version").unwrap();
        if !String::from_utf8(version).unwrap().contains("-nightly") {
            eprintln!("skipping foreign profile fixture: strict recipe requires nightly Cargo");
            return;
        }
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = dir.path();
        let manifest = root.join("Cargo.toml");
        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir_all(root.join("helper/src")).unwrap();
        fs::write(
            &manifest,
            "[workspace]\n[package]\nname = \"profile-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nhelper = { path = \"helper\" }\n\
             [profile.dev.build-override]\ndebug = 2\nsplit-debuginfo = \"unpacked\"\n\
             [profile.dev.package.helper]\nsplit-debuginfo = \"packed\"\n\
             [profile.test.build-override]\ndebug = 2\nsplit-debuginfo = \"unpacked\"\n",
        )
        .unwrap();
        fs::write(
            root.join("helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("helper/src/lib.rs"), "pub fn example() {}\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn example() { helper::example(); }\n").unwrap();
        fs::write(root.join("build.rs"), "fn main() {}\n").unwrap();
        let metadata = cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec().unwrap();
        let packages = Packages::new(&metadata, true).unwrap();
        let package = &packages.ids[&metadata.root_package().unwrap().id.repr];
        let selected = BTreeSet::from([package.clone()]);
        // Simulate an MSVC verifier of an Apple leg using a planning-only cross-target graph.
        let host = Applicability {
            declarations: &[],
            resolve: &[],
            native: NATIVE,
            cfg: &[],
            platforms: None,
        };
        let leg = Applicability {
            native: "x86_64-apple-darwin",
            ..host
        };
        let recipe = Recipe {
            manifest: &manifest,
            selectors: &[],
            locked: true,
            split_debuginfo: None,
        };
        let host_recipe = recipe.for_strict_target(host.native).unwrap();
        assert_eq!(host_recipe.split_debuginfo, Some("packed"));
        let recipe = recipe.for_strict_target(leg.native).unwrap();
        let mut graph = unit_graph(recipe.command(Phase::Plain).args(["--target", leg.native])).unwrap();
        let helper = graph.units.iter().find(|unit| unit.target.name == "helper").unwrap();
        assert_eq!(helper.profile["split_debuginfo"], "packed");
        project_native(&mut graph, &packages, &host, &leg).unwrap();
        let plan = Plan::parse(graph, &packages, &selected, Phase::Plain).unwrap();
        let mut check = CheckEvidence {
            phase: Phase::Plain,
            expected: plan.expected,
            harnesses: plan.harnesses,
            observed: vec![],
        };
        recipe.verify(&check, &packages, &selected, &host, &leg).unwrap();
        let build = check
            .expected
            .iter_mut()
            .find(|bucket| bucket.job.consumer.mode == "build" && bucket.job.consumer.target.kind == ["custom-build"])
            .unwrap();
        let mut profile: Value = serde_json::from_str(&build.job.consumer.plan_profile).unwrap();
        assert_eq!(profile["debuginfo"], 2);
        assert_eq!(profile["split_debuginfo"], "off");
        profile["split_debuginfo"] = host_recipe.split_debuginfo.unwrap().into();
        build.job.consumer.plan_profile = serde_json::to_string(&profile).unwrap();
        let error = recipe.verify(&check, &packages, &selected, &host, &leg).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("plan differs from independent Cargo target/job coverage")
        );

        let mut command = Command::new(cargo);
        command.args([
            "test",
            "--doc",
            "--all-features",
            "--locked",
            "--target",
            leg.native,
            "--manifest-path",
        ]);
        command.arg(&manifest);
        recipe.pin_profile(&mut command);
        let mut graph = unit_graph(&mut command).unwrap();
        project_native(&mut graph, &packages, &host, &leg).unwrap();
        let docs = project_doctest(graph, &packages, package).unwrap();
        let profile: Value = serde_json::from_str(&docs.consumer.plan_profile).unwrap();
        assert_eq!(profile["split_debuginfo"], "off");
        recipe.verify_doctest(&docs, &packages, &host, &leg).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "queries Cargo metadata and unit graphs through subprocesses")]
    fn foreign_plans_ignore_normal_dependencies_only_for_build_script_host_units() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = fixture.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("helper").join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [workspace]\nmembers = [\"helper\"]\nresolver = \"2\"\n\
             [target.'cfg(windows)'.dependencies]\nhelper = { path = \"helper\" }\n",
        )
        .unwrap();
        fs::write(root.join("src").join("lib.rs"), "").unwrap();
        fs::write(root.join("build.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("helper").join("src").join("lib.rs"), "").unwrap();
        fs::write(
            root.join("helper").join("Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let metadata = cargo_metadata::MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .exec()
            .unwrap();
        let packages = Packages::new(&metadata, true).unwrap();
        let host = Applicability {
            declarations: &[],
            resolve: &[],
            native: "aarch64-pc-windows-msvc",
            cfg: &["windows".parse().unwrap()],
            platforms: None,
        };
        let leg = Applicability {
            declarations: &[],
            resolve: &[],
            native: "x86_64-unknown-linux-gnu",
            cfg: &["unix".parse().unwrap()],
            platforms: None,
        };
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command
            .env("RUSTC_BOOTSTRAP", "1")
            .args(["check", "--target", leg.native, "--manifest-path"]);
        command.arg(root.join("Cargo.toml"));
        let mut graph = unit_graph(&mut command).unwrap();
        project_native(&mut graph, &packages, &host, &leg).unwrap();

        let manifest = root.join("Cargo.toml");
        let contents = fs::read_to_string(&manifest).unwrap();
        fs::write(&manifest, format!("{contents}\n[lib]\nproc-macro = true\n")).unwrap();
        let metadata = cargo_metadata::MetadataCommand::new().manifest_path(&manifest).exec().unwrap();
        let packages = Packages::new(&metadata, true).unwrap();
        let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command
            .env("RUSTC_BOOTSTRAP", "1")
            .args(["check", "--target", leg.native, "--manifest-path"])
            .arg(&manifest);
        let mut graph = unit_graph(&mut command).unwrap();
        let error = project_native(&mut graph, &packages, &host, &leg).unwrap_err();
        assert!(error.to_string().contains("platform-dependent edge helper"), "{error}");
    }

    fn all_targets_observations() -> [Observation; 2] {
        let variant = |package: &str| Variant {
            target: Target {
                package: package.into(),
                kind: vec!["lib".into()],
                name: package.into(),
                source: "src/lib.rs".into(),
            },
            mode: "check".into(),
            platform: None,
            profile: String::new(),
            plan_profile: String::new(),
            features: BTreeSet::new(),
        };
        let edge = Edge {
            alias: "dep".into(),
            producer: variant("dep"),
            public: false,
            no_prelude: false,
            no_unused: false,
        };
        let job = Job {
            consumer: variant("root"),
            edges: vec![edge.clone()],
        };
        let observation = |id: &str, test_harness| Observation {
            id: id.into(),
            phase: Phase::AllTargets,
            job: job.clone(),
            test_harness,
            test_compilation: test_harness,
            lint_unused: BTreeSet::new(),
            slots: vec![Slot {
                edge: edge.clone(),
                members: vec![0],
                unused: false,
            }],
        };
        [observation("0", false), observation("1", true)]
    }

    #[test]
    fn a_valid_positive_does_not_cover_incomplete_or_replayed_jobs() {
        let declaration = Declaration {
            manifest: "Cargo.toml".into(),
            owner: "root".into(),
            name: "dep".into(),
            package: "dep".into(),
            target: None,
            kind: Kind::Normal,
            optional: false,
            default_features: true,
            activators: BTreeSet::new(),
            features: BTreeSet::new(),
            requirement: "*".into(),
            exclusion: None,
        };
        let app = Applicability {
            declarations: &[declaration],
            resolve: &[Resolution {
                declaration: 0,
                producer: "dep".into(),
                alias: "dep".into(),
            }],
            native: "aarch64-pc-windows-msvc",
            cfg: &[],
            platforms: None,
        };
        let [positive, harness] = all_targets_observations();
        let job = &positive.job;
        let evidence = |observed| CheckEvidence {
            phase: Phase::AllTargets,
            expected: vec![Bucket {
                job: job.clone(),
                count: 2,
            }],
            harnesses: vec![Harnesses {
                target: job.consumer.target.clone(),
                count: 1,
            }],
            observed,
        };
        evidence(vec![positive.clone(), harness.clone()]).validate(&app).unwrap();
        let error = evidence(vec![positive.clone()]).validate(&app).unwrap_err();
        assert!(error.to_string().contains("compiler jobs do not cover"), "{error}");
        for (damaged, expected) in [
            (
                Observation {
                    id: "0".into(),
                    ..harness.clone()
                },
                "duplicate or wrong-phase compiler job",
            ),
            (
                Observation {
                    test_harness: false,
                    ..harness.clone()
                },
                "actual harnesses do not match requested target coverage",
            ),
            (
                Observation {
                    phase: Phase::Plain,
                    ..harness.clone()
                },
                "duplicate or wrong-phase compiler job",
            ),
            (
                Observation {
                    slots: Vec::new(),
                    ..harness.clone()
                },
                "extern slots or declaration membership",
            ),
            (
                Observation {
                    lint_unused: BTreeSet::from(["unrelated".into()]),
                    ..harness.clone()
                },
                "unused extern diagnostics do not match",
            ),
            (
                Observation {
                    test_compilation: false,
                    ..harness
                },
                "is not a test compilation",
            ),
        ] {
            let error = evidence(vec![positive.clone(), damaged]).validate(&app).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }
}
