// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Walking the workspace to decide which files to parse and which mutants to plan.

mod patterns;
use core::any::type_name;
use core::iter::once;
use core::num::NonZero;
#[cfg(test)]
use core::num::NonZeroU32;
use core::panic::AssertUnwindSafe;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::{fmt, mem};
use std::ffi::OsStr;
use std::panic::{catch_unwind, resume_unwind};
use std::sync::{Barrier, Mutex, OnceLock, PoisonError, mpsc};
use std::{fs, thread};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_metadata::{CargoOpt, Metadata, MetadataCommand, Target, TargetKind};
use patterns::FilePatterns;
use regex::RegexSet;
use syn::visit::{self, Visit};
use walkdir::WalkDir;

use super::compile_fail::{CompileFailTarget, compile_fail_targets};
use super::glob::normalize_separators;
use super::killers::Killers;
use super::{Diff, Plan, TargetFile, module_identities, modules};
use crate::cfg::{CfgSet, Cfgs, features};
use crate::commands::{FeatureArgs, SelectArgs};
#[cfg(test)]
use crate::discover::shard::shard_of;
use crate::discover::shard::{Partition, ShardSlots};
use crate::error::{Error, error};
use crate::exec::CargoOptions;
use crate::model::{Channel, Interner, Mutant, MutantId, Outcome, Suppression};
use crate::ops::collect;
use crate::ops::registry::Selection;
use crate::parse::SourceFile;
use crate::report::encode_controls;
use crate::{HashMap, HashSet, Result, suppress};

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "survey/resource_evidence_tests.rs"]
mod resource_evidence_tests;

#[cfg(any(test, feature = "internals"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod native_test_util;

/// Builds the plan for a run.
///
/// `notify` is called with a short human-readable message, so the caller can drive a progress
/// display without this module knowing anything about terminals. It is called once with the size
/// of the job before the files are parsed, and once per package afterwards carrying what that
/// package actually yielded — the counts do not exist until the parse is done.
#[cfg(test)]
pub fn plan(args: &SelectArgs, selection: &Selection, shard: Option<(u32, u32)>, notify: &mut impl FnMut(&str)) -> Result<Plan> {
    let survey = Survey::new(args, shard)?;

    plan_survey(survey, selection, notify)
}

/// Builds a plan for the Cargo options the caller has already resolved.
///
/// Commands that have merged `gamma.toml` into their run arguments pass the same options
/// here for every discovery pass. Re-reading the file after an edit has begun could mix the first
/// pass's plan with a later configuration generation.
pub(crate) fn plan_for_build(
    args: &SelectArgs,
    selection: &Selection,
    shard: Option<ShardSlots>,
    cargo: &CargoOptions,
    notify: &mut impl FnMut(&str),
) -> Result<Plan> {
    plan_for_build_with_target(args, selection, shard, cargo, notify).map(|(plan, _target)| plan)
}

/// Builds a plan and returns Cargo's resolved target directory from the same metadata pass.
pub(crate) fn plan_for_build_with_target(
    args: &SelectArgs,
    selection: &Selection,
    shard: Option<ShardSlots>,
    cargo: &CargoOptions,
    notify: &mut impl FnMut(&str),
) -> Result<(Plan, Utf8PathBuf)> {
    // #[gamma::skip(literal.bool_flip, tag = "native-boundary", reason = "Only a real Cargo metadata invocation with external dependencies distinguishes cache discovery here. The metadata command and both input policies are tested separately.")]
    let survey = Survey::for_build_with_cache_inputs(args, shard, cargo, false)?;
    let target = survey.target.clone();

    plan_survey(survey, selection, notify).map(|plan| (plan, target))
}

/// Scans one resolved survey into a plan.
fn plan_survey(survey: Survey, selection: &Selection, notify: &mut impl FnMut(&str)) -> Result<Plan> {
    // Parsing is the expensive half of discovery and says nothing while it runs, so its size is
    // announced before it starts rather than leaving the display silent.
    notify(&format!("{} for mutants", crate::report::quantity(survey.files.len(), "file")));

    let mut ordinals = 0;
    let scanned = survey.scan(None, selection, &mut ordinals)?;

    report_by_package(&survey.files, &scanned.mutants, notify);

    Ok(survey.into_plan(scanned))
}

/// The workspace, its files and its shape, worked out without parsing a line of source.
///
/// Discovery divides in two. Working out which files are worth mutating costs a cargo metadata
/// call and a directory walk; parsing them costs far more. Splitting the two lets a run copy the
/// workspace and then scan, instrument and build one package at a time, rather than parsing
/// everything before anything else can start.
pub struct Survey {
    /// Absolute path of the workspace root.
    pub root: Utf8PathBuf,

    /// Cargo's resolved target directory for the original workspace.
    pub target: Utf8PathBuf,

    /// Every file worth mutating, sorted by path.
    pub files: Vec<TargetFile>,

    /// Every mutable source file walked for each selected package, including files excluded from
    /// mutation by `--file` or `--in-diff`.
    ///
    /// Excluded files still supply module declarations and `Default` implementations, so the
    /// evidence graph must be wider than the mutation population.
    declaration_files: HashMap<String, Vec<Utf8PathBuf>>,
    declaration_cache: DeclarationCache,

    /// For each workspace package, the workspace packages its test binaries can reach.
    pub reach: HashMap<String, HashSet<String>>,

    /// The packages cargo itself would act on here, sorted.
    ///
    /// This is the whole of `--package`, `--workspace` and the invocation directory resolved to a
    /// package list, and it is deliberately wider than [`Self::packages`]: a `--file` or
    /// `--in-diff` filter narrows what gets mutated without narrowing what cargo would build and
    /// test. It is the ceiling on the oracle, so it has to be the set cargo would select rather
    /// than the set that turned out to hold mutants, or
    /// mutating one file would quietly withdraw the rest of the package's own tests.
    pub selected: Vec<String>,

    /// Every test target the workspace declares, by name, sorted and deduplicated.
    ///
    /// This is the population `--include-test` and `--exclude-test` are checked against, and it is
    /// deliberately wider than the set of binaries a given run builds. A target gated behind
    /// `required-features` is declared here and compiled only when those features are on, so
    /// checking against what was built would reject a pattern in `gamma.toml` on every run that
    /// did not happen to enable them — which is precisely the run the pattern exists to survive.
    /// Collected across every workspace member, since `--package` chooses what to mutate while
    /// these patterns choose what judges it.
    pub tests: Vec<String>,

    /// Library unit-test harnesses Cargo may build, retaining package ownership.
    pub(crate) library_tests: Vec<LibraryTestTarget>,

    /// Every test target that appears to run the compiler rather than the code under test.
    ///
    /// Kept beside `tests` because it is a property of what the workspace declares rather than of
    /// what this run happens to build, and because the run that most needs to hear about one is the
    /// run that has not yet paid for it.
    pub compile_fail: Vec<CompileFailTarget>,

    /// For each package, the positions in `files` that belong to it, in `files` order.
    ///
    /// A real run never scans the whole workspace at once — it scans a package at a time, across
    /// every dependency stage — so selecting a package's files by filtering the flat list would
    /// walk every file in the workspace once per package. That term is packages times files, which
    /// is invisible on a small tree and quadratic on a monorepo.
    ///
    /// Positions rather than a second copy of the files, and positions in `files` order rather than
    /// any order of their own, because the deterministic path order is what makes two scans of the
    /// same workspace produce the same population.
    by_package: HashMap<String, Vec<usize>>,

    /// For each package, its crate roots — the lib and bin entry points the module tree hangs off.
    roots: HashMap<String, Vec<Utf8PathBuf>>,

    /// For each package, where its manifest sits relative to the workspace root, and its version.
    ///
    /// A bare `--package name` is ambiguous whenever a workspace member shares its name with a
    /// crate in the dependency graph, which happens routinely: a crate that dev-depends on a
    /// published version of itself, or two members of a graph that both vendor a common name.
    /// Cargo then refuses the build, and refuses it *before* producing any JSON, so the failure
    /// arrives with no diagnostics to attribute and looks like the tree simply not compiling.
    /// Keeping the manifest location lets every build name its packages exactly.
    specs: HashMap<String, (Utf8PathBuf, String)>,

    /// For each package, the configuration predicates that hold when it is built.
    ///
    /// Code the compiler will strip produces no mutants, because a guard there is never compiled
    /// and no test could activate it. Resolved once here rather than per file, since a `rustc`
    /// call and a feature closure per source file would dominate discovery.
    cfgs: Cfgs,

    /// Every directory a workspace target has sources in, deduplicated and sorted.
    ///
    /// Wider than [`Self::files`] on purpose: it includes the targets this run will never mutate,
    /// integration tests above all, because that is where a great many of the tests that convict
    /// mutants actually live. Only [`Self::killers`] reads it, and only under `--incremental`.
    pub(super) source_dirs: Vec<Utf8PathBuf>,

    /// Local path dependencies Cargo can read outside the workspace root.
    ///
    /// They are not mutation candidates, but their bytes can change what a workspace package
    /// compiles or what its tests observe. The record snapshot captures them separately.
    external_inputs: Vec<Utf8PathBuf>,
    resource_dependencies: Vec<super::resource_dependencies::Dependency>,

    /// Whether a build script may have read an external path Cargo does not report.
    untracked_build_script_inputs: bool,

    diff: Option<Diff>,
    name_patterns: Option<RegexSet>,
    /// The active shard's virtual slots. Without weights, each shard owns one slot.
    shard: Option<ShardSlots>,
    only_mutants: Option<HashSet<MutantId>>,
    settled: HashMap<MutantId, super::Settled>,
    exclude_trait_impls: Vec<String>,
}

impl fmt::Debug for Survey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(type_name::<Self>())
            .field("root", &self.root)
            .field("target", &self.target)
            .field("files", &self.files.len())
            .field("declaration_packages", &self.declaration_files.len())
            .field("selected_packages", &self.selected.len())
            .field("tests", &self.tests.len())
            .field("source_directories", &self.source_dirs.len())
            .field("external_inputs", &self.external_inputs.len())
            .finish_non_exhaustive()
    }
}

/// What scanning some part of the workspace yielded.
#[derive(Debug, Default)]
pub struct Scanned {
    /// The mutants found, with ordinals already assigned to the live ones.
    pub mutants: Vec<Mutant>,

    /// How many were suppressed by an explicit policy. They stay in `mutants`, marked as ignored.
    pub suppressed: usize,

    /// The skip directives that suppressed nothing, though this run offered them the chance.
    pub idle: Vec<suppress::Idle>,

    /// How many live mutants sharding excluded. These are counted rather than kept.
    pub sharded_out: usize,

    /// How many mutants an earlier report had already settled.
    ///
    /// They are kept, carrying the verdict that report gave them, so the score is over the whole
    /// population rather than over the part of it this run happened to retry.
    pub settled_out: usize,

    /// A digest of the normalized source each analyzed file held when its mutants were derived.
    ///
    /// A leading UTF-8 BOM is omitted just as it is during parsing, so source-edit generation
    /// checks compare the representation that supplied their line numbers.
    ///
    /// A command that edits source works from line numbers this scan decided, and applies them
    /// later — for `suppress`, after a whole measured run, which can be hours. Whoever owns the
    /// tree may have written to it in between, and a line number means nothing against text it was
    /// not computed from. This is what lets the edit refuse rather than delete the wrong line.
    pub digests: HashMap<Utf8PathBuf, String>,

    /// The retained source generation, including a leading UTF-8 BOM when the input had one.
    ///
    /// Parsing, spans, and digests use the corresponding normalized text without that BOM.
    pub sources: HashMap<Utf8PathBuf, String>,

    /// Files that were found but could not be analyzed, each already a complete diagnostic.
    ///
    /// These contributed no mutants, so they are missing from both halves of the score's fraction
    /// and the score is silently a claim about less code than the caller asked about. Reporting
    /// them is not optional: a skipped file that nobody mentions is indistinguishable from a file
    /// with nothing worth mutating in it.
    pub skipped: Vec<String>,
}

impl Survey {
    #[cfg(test)]
    pub(crate) fn from_checked_fixture() -> Self {
        native_test_util::checked_survey(Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")))
    }

    #[cfg(test)]
    pub(crate) fn from_test_root(root: Utf8PathBuf) -> Self {
        let mut survey = native_test_util::checked_survey(Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        survey.target = root.join("target");
        survey.root = root;
        survey.files.clear();
        survey.by_package.clear();
        survey.roots.clear();
        survey
    }

    /// Finds the workspace and the files worth mutating, without parsing any of them.
    ///
    /// The build this describes is the one the configuration file and the environment ask for.
    /// A caller that has already settled the run's cargo options — the run itself does, from
    /// flags the selection arguments do not carry — should use [`Survey::for_build`] instead, so
    /// that the predicates discovery evaluates are the ones the compiler will.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration or cargo metadata cannot be read, a named package does
    /// not exist, or the diff cannot be parsed.
    #[cfg(test)]
    pub fn new(args: &SelectArgs, shard: Option<(u32, u32)>) -> Result<Self> {
        let config = crate::config::Config::resolve(args)?;
        let cargo = config.cargo_options();

        Self::for_build(args, shard, &cargo)
    }

    /// Finds the files worth mutating for a build with these cargo options.
    ///
    /// Discovery and the build have to agree about what is compiled: a file surveyed under one
    /// target, profile or set of `--cfg` flags and compiled under another produces guards in code
    /// the compiler never sees, and drops mutants from code it does. The options the build will
    /// use are therefore what the configuration predicates are derived from; see
    /// [`CargoOptions::cfg_build`].
    ///
    /// The feature selection is read from both places it can be written. A selector passed through
    /// `-C`/`--cargo-arg`, or configured as a `gamma.toml` `cargo_args` entry, reaches the cargo
    /// this run invokes just as gamma's own `--features` does, so the closure and the metadata are
    /// resolved under the union of the two; see [`features::from_extra`].
    ///
    /// # Errors
    ///
    /// Returns an error if the supplied count and index conflict with the weights or are invalid,
    /// cargo metadata cannot be read, a named package does not exist, or the diff cannot be parsed.
    /// Passing `None` disables sharding regardless of the selection arguments.
    pub fn for_build(args: &SelectArgs, shard: Option<(u32, u32)>, cargo: &CargoOptions) -> Result<Self> {
        Self::for_build_with_cache_inputs(args, Self::shard_slots(args, shard)?, cargo, false)
    }

    fn shard_slots(args: &SelectArgs, shard: Option<(u32, u32)>) -> Result<Option<ShardSlots>> {
        let Some((count, index)) = shard else {
            return Ok(None);
        };
        Ok(Partition::resolve(Some(count), Some(index), args.shard_weights.as_slice().into())?
            .as_ref()
            .map(Partition::slots))
    }

    // #[gamma::skip(all, reason = "survey construction integrates Cargo metadata, filesystem discovery, and process toolchain state; deterministic component tests cover normalization while isolated mutations are platform-dependent")]
    pub(crate) fn for_build_with_cache_inputs(
        args: &SelectArgs,
        shard: Option<ShardSlots>,
        cargo: &CargoOptions,
        cache_inputs: bool,
    ) -> Result<Self> {
        cargo.validate()?;

        let name_patterns = if args.name_patterns.is_empty() {
            None
        } else {
            Some(RegexSet::new(&args.name_patterns).map_err(|error| error!("invalid --re pattern: {error}").usage())?)
        };

        let features = features::from_extra(&args.features, &cargo.extra);
        let metadata = load_survey_metadata_using(&args.dir, &features, cache_inputs, MetadataCommand::exec)?;
        let root = Utf8PathBuf::from(metadata.workspace_root.as_str());
        let external_inputs = if cache_inputs {
            external_path_inputs_from_metadata(&metadata, &root)?
        } else {
            ExternalPathInputs::default()
        };
        Self::for_build_with_metadata(
            args,
            name_patterns,
            shard,
            cargo,
            &features,
            &metadata,
            external_inputs,
            cache_inputs,
            CargoOptions::validate_profile,
            configuration,
            walk_rust_files_excluding,
            validate_trait_exclusions,
            Diff::read,
        )
    }

    #[cfg(test)]
    pub(crate) fn for_build_using(
        args: &SelectArgs,
        shard: Option<(u32, u32)>,
        cargo: &CargoOptions,
        read_metadata: impl FnOnce(&MetadataCommand) -> std::result::Result<Metadata, cargo_metadata::Error>,
    ) -> Result<Self> {
        let shard = Self::shard_slots(args, shard)?;
        cargo.validate()?;

        let name_patterns = if args.name_patterns.is_empty() {
            None
        } else {
            Some(RegexSet::new(&args.name_patterns).map_err(|error| error!("invalid --re pattern: {error}").usage())?)
        };

        let features = features::from_extra(&args.features, &cargo.extra);
        let metadata = load_survey_metadata_using(&args.dir, &features, false, read_metadata)?;
        Self::for_build_with_metadata(
            args,
            name_patterns,
            shard,
            cargo,
            &features,
            &metadata,
            ExternalPathInputs::default(),
            false,
            CargoOptions::validate_profile,
            configuration,
            walk_rust_files_excluding,
            validate_trait_exclusions,
            Diff::read,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "workspace selection is one ordered metadata pass with explicit test seams"
    )]
    fn for_build_with_metadata(
        args: &SelectArgs,
        name_patterns: Option<RegexSet>,
        shard: Option<ShardSlots>,
        cargo: &CargoOptions,
        features: &FeatureArgs,
        metadata: &Metadata,
        external_inputs: ExternalPathInputs,
        cache_inputs: bool,
        validate_profile: impl FnOnce(&CargoOptions, &Utf8Path) -> Result<()>,
        configuration: impl FnOnce(&Utf8Path, &CargoOptions, &HashMap<String, Vec<String>>) -> Cfgs,
        mut walk: impl FnMut(&Utf8Path, &[Utf8PathBuf]) -> Result<Vec<Utf8PathBuf>>,
        validate_exclusions: impl FnOnce(&[String], &[TargetFile], &Cfgs) -> Result<()>,
        read_diff: impl FnOnce(&Utf8Path) -> Result<Diff>,
    ) -> Result<Self> {
        let root = Utf8PathBuf::from(metadata.workspace_root.as_str());
        validate_profile(cargo, &root)?;
        let target = Utf8PathBuf::from(metadata.target_directory.as_str());
        let ExternalPathInputs {
            roots: external_roots,
            has_build_scripts,
            resource_dependencies: cached_resource_dependencies,
        } = external_inputs;
        let resource_dependencies = if cache_inputs {
            cached_resource_dependencies
        } else {
            super::resource_dependencies::of(metadata)
        };
        let enabled = features::enabled(metadata, features);
        let mut files: Vec<TargetFile> = Vec::new();
        let mut seen: HashSet<Utf8PathBuf> = HashSet::default();
        let mut exclusion_files: Vec<TargetFile> = Vec::new();
        let mut exclusion_seen: HashSet<(Utf8PathBuf, String)> = HashSet::default();
        let mut declaration_files: HashMap<String, Vec<Utf8PathBuf>> = HashMap::default();
        let mut declaration_seen: HashSet<Utf8PathBuf> = HashSet::default();
        let mut roots: HashMap<String, Vec<Utf8PathBuf>> = HashMap::default();
        let mut specs: HashMap<String, (Utf8PathBuf, String)> = HashMap::default();
        let mut source_dirs: HashSet<Utf8PathBuf> = HashSet::default();
        let mut directory_files: HashMap<Utf8PathBuf, Vec<Utf8PathBuf>> = HashMap::default();

        let mut diff = args.in_diff.as_ref().map(|path| read_diff(path)).transpose()?;
        let patterns = FilePatterns::new(args);

        // Only collected when there is something to check, since it is one string per Rust file in
        // the workspace and the overwhelmingly common case has no patterns at all. A diff needs the
        // same list, to say which workspace file each path it names refers to.
        let checking_patterns = !args.files.is_empty() || !args.exclude_files.is_empty();
        let checking_exclusions = !args.exclude_trait_impls.is_empty();
        let collecting_walked = checking_patterns || diff.is_some();
        let mut walked: Vec<Utf8PathBuf> = Vec::new();
        let mut diff_only_directories = HashSet::default();
        let mut diff_only_exclusions = Vec::new();
        // #[gamma::skip(cond.always_true, reason = "Without a diff this exclusion vector is never passed to walk: its sole consumer is guarded by diff.is_some(). Populating it eagerly only allocates unused paths.", tag = "equivalent")]
        if diff.is_some() {
            // #[gamma::skip(collection.reverse_array, reason = "These paths are used only by an any-equality directory exclusion predicate; reversing them changes no excluded directory.", tag = "equivalent")]
            diff_only_exclusions.extend([target.clone(), root.join("target"), root.join(".git")]);
            for package in metadata.workspace_packages() {
                let directory = package
                    .manifest_path
                    .parent()
                    .expect("Cargo metadata manifest paths name a Cargo.toml file");
                // #[gamma::skip(collection.reverse_array, reason = "These paths are used only by an any-equality directory exclusion predicate; reversing them changes no excluded directory.", tag = "equivalent")]
                diff_only_exclusions.extend([directory.join("target"), directory.join(".git")]);
            }
            // #[gamma::skip(iter.remove_sort, reason = "The directory walker tests exclusion membership with any equality, independent of order. Adjacent duplicates left by dedup without sorting repeat a pure predicate only.", tag = "equivalent")]
            diff_only_exclusions.sort();
            // #[gamma::skip(iter.remove_dedup, reason = "The directory walker tests exclusion membership with any equality; repeating an identical excluded path changes neither traversal nor errors.", tag = "equivalent")]
            diff_only_exclusions.dedup();
        }

        if let Some(named) = unknown_packages(metadata, args) {
            return Err(error!("no package named `{named}` in this workspace").usage());
        }

        let selected = selected_packages(metadata, args);
        let mut resource_roots = metadata
            .workspace_packages()
            .into_iter()
            .filter(|package| selected.contains(package.name.as_str()))
            .flat_map(|package| package.targets.iter().map(|target| target.src_path.to_string()))
            .collect::<HashSet<_>>();
        super::resource_dependencies::extend_roots(&mut resource_roots, &resource_dependencies);

        for package in metadata.workspace_packages() {
            let mutating = selected.contains(package.name.as_str());
            let resource_only = package
                .targets
                .iter()
                .any(|target| resource_roots.contains(target.src_path.as_str()));

            let directory = package
                .manifest_path
                .parent()
                .expect("Cargo metadata manifest paths name a Cargo.toml file");
            let relative = directory
                .strip_prefix(&root)
                .unwrap_or_else(|_outside| Utf8Path::new(""))
                .to_owned();
            let _replaced = specs.insert(package.name.to_string(), (relative, package.version.to_string()));

            // A package this run does not mutate is still walked when patterns need checking. The
            // patterns usually live in `gamma.toml` and are written once for the whole workspace,
            // whereas `--package` narrows a single run; validating them against the narrowed set
            // would reject a correct config on every run that happened to select another package.
            // #[gamma::skip(cond.always_false, reason = "removing this fast path only walks unselected targets whose files are still rejected by the mutating guard below")]
            if !checking_patterns && !checking_exclusions && !resource_only {
                continue;
            }

            for target in &package.targets {
                // Before the mutability filter, so that the tests which judge this workspace are
                // indexed whether or not their own target is one this run would mutate.
                if (mutating || checking_patterns || checking_exclusions)
                    && let Some(directory) = Utf8Path::new(target.src_path.as_str()).parent()
                {
                    let _added = source_dirs.insert(directory.to_owned());
                }

                if !is_mutable_target(target, enabled.get(package.name.as_str())) {
                    if diff.is_some() && (mutating || checking_patterns || checking_exclusions) {
                        let source = Utf8Path::new(target.src_path.as_str());
                        walked.push(placed_under(&root, source, &package.name)?);
                        // Build scripts live at the package root; do not recursively inventory
                        // that directory and its build artifacts just to recognize build.rs.
                        if !target.kind.contains(&TargetKind::CustomBuild)
                            && let Some(directory) = source.parent()
                            && diff_only_directories.insert(directory)
                        {
                            for absolute in walk(directory, &diff_only_exclusions)? {
                                walked.push(placed_under(&root, &absolute, &package.name)?);
                            }
                        }
                    }
                    continue;
                }

                let source_root = Utf8Path::new(target.src_path.as_str());

                // The module tree is walked from here to find the files that exist only for tests,
                // so a root is recorded whether or not it survives the filters below: a crate root
                // excluded from mutation still says what the rest of the crate is.
                if
                // #[gamma::skip(logical.or_remove_left, reason = "resource_roots is seeded with every target of every selected package before iteration. A selected package with targets therefore has resource_only=true; a targetless selected package has an empty target loop. Dropping mutating from these target guards preserves all reachable effects.", tag = "equivalent")]
                mutating || resource_only {
                    roots.entry(package.name.to_string()).or_default().push(source_root.to_owned());
                }

                let directory = source_root.parent().expect("Cargo target source paths are absolute file paths");

                if !directory_files.contains_key(directory) {
                    let found = walk(directory, &[])?;
                    let _previous = directory_files.insert(directory.to_owned(), found);
                }
                for absolute in &directory_files[directory] {
                    let relative = placed_under(&root, absolute, &package.name)?;

                    // #[gamma::skip(all, reason = "widening this internal validation list only adds unused entries or duplicate syntax trees to an idempotent name set")]
                    if checking_exclusions && exclusion_seen.insert((absolute.clone(), package.name.to_string())) {
                        exclusion_files.push(TargetFile {
                            path: relative.clone(),
                            absolute: absolute.clone(),
                            package: package.name.to_string(),
                            source: None,
                        });
                    }

                    // #[gamma::skip(cond.always_true, reason = "collecting paths when neither patterns nor a diff consume them changes only discovery allocation")]
                    if
                    // #[gamma::skip(logical.and_remove_left, reason = "If collecting_walked is false there are neither file patterns nor a diff; the additional walked paths have no consumer. If true, removing the conjunct changes nothing.", tag = "equivalent")]
                    collecting_walked && (mutating || checking_patterns || checking_exclusions) {
                        walked.push(relative.clone());
                    }

                    // #[gamma::skip(cond.always_true, reason = "duplicate declaration parses contribute the same idempotent module edges and only add discovery work")]
                    if (
                        // #[gamma::skip(logical.or_remove_left, reason = "resource_roots is seeded with every target of every selected package before iteration. A selected package with targets therefore has resource_only=true; a targetless selected package has an empty target loop. Dropping mutating from these target guards preserves all reachable effects.", tag = "equivalent")]
                        mutating || resource_only
                    ) && declaration_seen.insert(absolute.clone())
                    {
                        declaration_files
                            .entry(package.name.to_string())
                            .or_default()
                            .push(absolute.clone());
                    }

                    if !mutating {
                        continue;
                    }

                    if !patterns.includes(&relative) {
                        continue;
                    }

                    // A lib and a bin target in one package usually share a source directory, so
                    // the same file is walked more than once. A set rather than a scan of what is
                    // already held, because a large workspace makes that scan quadratic.
                    if !seen.insert(absolute.clone()) {
                        continue;
                    }

                    files.push(TargetFile {
                        path: relative,
                        absolute: absolute.clone(),
                        package: package.name.to_string(),
                        source: None,
                    });
                }
            }
        }

        files.sort_by(|left, right| left.path.cmp(&right.path));

        normalize_file_lists(&mut declaration_files, &mut exclusion_files);

        let cfgs = configuration(&root, cargo, &enabled).feature_uncertainty(&features::uncertain_packages(
            metadata,
            &selected,
            features.all_features,
        ));
        validate_exclusions(&args.exclude_trait_impls, &exclusion_files, &cfgs)?;

        // The diff names files; only the workspace can say which files those are. Resolving it
        // needs the walk to have happened, and it fails rather than selects nothing when not one
        // of the paths it names turns out to be a file here.
        if let Some(diff) = diff.as_mut() {
            walked.sort();
            walked.dedup();
            let package_directories: Vec<Utf8PathBuf> = specs.values().map(|(directory, _version)| directory.clone()).collect();
            diff.resolve_excluding(
                &root,
                &walked,
                &package_directories,
                |path| patterns.excludes(path),
                || declared_module_targets(&declaration_files, &roots, &cfgs),
            )?;

            // A file the diff does not mention cannot contain a changed line, so it is dropped
            // before it is parsed rather than after, which is most of what makes `--in-diff` fast
            // enough to run on every pull request.
            files.retain(|file| diff.touches_file(&file.path));
        }

        if let Some(pattern) = patterns.unmatched(&walked, &root, &target) {
            return Err(error!(
                "no source file matches `{pattern}`; patterns are relative to the workspace root and use `/` on every platform"
            )
            .usage());
        }

        let mut by_package: HashMap<String, Vec<usize>> = HashMap::default();

        for (position, file) in files.iter().enumerate() {
            by_package.entry(file.package.clone()).or_default().push(position);
        }

        Ok(Self {
            root,
            target,
            files,
            declaration_files,
            declaration_cache: Mutex::default(),
            by_package,
            reach: reachable(metadata),
            selected: sorted(selected),
            tests: test_targets(metadata),
            library_tests: library_tests(metadata),
            compile_fail: compile_fail_targets(metadata),
            roots,
            specs,
            cfgs,
            diff,
            name_patterns,
            shard,
            only_mutants: None,
            settled: HashMap::default(),
            exclude_trait_impls: args.exclude_trait_impls.clone(),
            source_dirs: sorted(source_dirs),
            external_inputs: external_roots,
            resource_dependencies,
            untracked_build_script_inputs: has_build_scripts,
        })
    }

    /// Indexes the test functions this workspace declares right now.
    ///
    /// Only worth building for a run that is about to carry an earlier report's kills forward; see
    /// [`Killers`] for why the names are read out of the sources rather than out of a harness.
    ///
    /// A directory that cannot be walked contributes nothing here rather than failing the run,
    /// which is the opposite of what the same walk does when it builds the population — and for
    /// the opposite reason. A file missing from *this* index can only make a recorded kill
    /// unconfirmable, and an unconfirmed kill is re-run rather than believed, so the error costs
    /// time. A file missing from the population is a mutant nobody measures and a score nobody can
    /// see is wrong.
    #[must_use]
    pub fn killers(&self) -> Killers {
        self.killers_with_reader(|path| fs::read(path))
    }

    fn killers_with_reader(&self, read: impl FnMut(&Utf8Path) -> std::io::Result<Vec<u8>>) -> Killers {
        let mut files = Vec::new();
        let mut complete = true;

        for directory in &self.source_dirs {
            match walk_rust_files(directory) {
                Ok(found) => files.extend(found),
                Err(_failure) => {
                    complete =
                // #[gamma::skip(assign_value.default, reason = "The assigned false is exactly the inferred primitive type's Default value.", tag = "equivalent")]
                false;
                }
            }
        }

        files.sort();
        files.dedup();
        Killers::scan_complete_with(&files, complete, read)
    }

    /// Local path dependency roots a cache snapshot must include.
    #[must_use]
    pub(crate) fn external_inputs(&self) -> &[Utf8PathBuf] {
        &self.external_inputs
    }

    /// Whether cache reuse must be disabled because a build script can read untracked paths.
    #[must_use]
    pub(crate) const fn has_untracked_build_script_inputs(&self) -> bool {
        self.untracked_build_script_inputs
    }

    /// Adopts the verdicts an earlier report already settled, before ordinals are handed out.
    ///
    /// A settled mutant is not run again — it takes no ordinal, is never instrumented and is never
    /// announced as work — but it keeps its place in the population wearing the verdict it earned.
    /// Dropping it instead would make the run report on the subset it retried: the score would be
    /// computed over a handful of survivors, `--min-score` would be judged against that, and the
    /// report written out could not be fed to the next iteration because it no longer describes the
    /// whole population.
    pub fn settle(&mut self, settled: HashMap<MutantId, Outcome>) {
        self.settled = settled
            .into_iter()
            .map(|(id, outcome)| {
                (
                    id,
                    super::Settled {
                        outcome,
                        compiler_reason: None,
                        killed_by: None,
                        killer: None,
                    },
                )
            })
            .collect();
    }

    pub(crate) fn settle_recorded(&mut self, settled: HashMap<MutantId, super::Settled>) {
        self.settled = settled;
    }

    /// Restricts discovery to the exact mutant identities named by an earlier report.
    pub fn retain_only(&mut self, mutants: HashSet<MutantId>) {
        self.only_mutants = Some(mutants);
    }

    /// The workspace packages that have files worth mutating, in a stable order.
    #[must_use]
    pub fn packages(&self) -> Vec<String> {
        let mut order: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::default();

        for file in &self.files {
            if seen.insert(file.package.as_str()) {
                order.push(file.package.clone());
            }
        }

        order
    }

    /// An empty plan for this workspace, to be filled in a package at a time.
    #[must_use]
    // #[gamma::skip(all, reason = "a skeleton intentionally uses identity zero counts until discovery fills them; plan construction tests cover the completed values")]
    pub fn skeleton(&self) -> Plan {
        Plan {
            root: self.root.clone(),
            files: self.files.clone(),
            mutants: Vec::new(),
            suppressed: 0,
            idle: Vec::new(),
            sharded_out: 0,
            settled_out: 0,
            skipped: Vec::new(),
            digests: HashMap::default(),
            reach: self.reach.clone(),
            specs: self.specs.clone(),
        }
    }

    /// Parses and mutates one package's files, or every file when `package` is `None`.
    ///
    /// `ordinals` carries the last ordinal handed out, so that packages scanned one after another
    /// number their mutants continuously. Ordinals name the live mutants to the guard runtime, so
    /// they have to be unique across the whole run, not within a package.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or parsed.
    pub fn scan(&self, package: Option<&str>, selection: &Selection, ordinals: &mut u32) -> Result<Scanned> {
        self.scan_excluding(package, selection, ordinals, None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "package selection, evidence provenance, and stable mutation numbering form one scan"
    )]
    pub(crate) fn scan_excluding(
        &self,
        package: Option<&str>,
        selection: &Selection,
        ordinals: &mut u32,
        exclusions: Option<&super::CompilerExclusions>,
    ) -> Result<Scanned> {
        let files: Vec<&TargetFile> = package.map_or_else(
            || self.files.iter().collect(),
            |wanted| {
                self.by_package
                    .get(wanted)
                    .map(|positions| positions.iter().filter_map(|&position| self.files.get(position)).collect())
                    .unwrap_or_default()
            },
        );

        let mut resource_roots: HashSet<String> = self
            .roots
            .iter()
            .filter(|(name, _)| package.is_none_or(|wanted| name.as_str() == wanted))
            .flat_map(|(_, roots)| roots.iter().map(ToString::to_string))
            .collect();
        super::resource_dependencies::extend_roots(&mut resource_roots, &self.resource_dependencies);
        let participating = |name: &str| {
            // #[gamma::skip(logical.or_remove_left, reason = "participating is called only on roots/declaration_files keys constructed together from mutable target roots. Every such package has at least one root. If package matches wanted (or None), all its roots were inserted into resource_roots immediately above, so the RHS any(root in resource_roots) is already true. Thus A implies B for each actual call, and removing A from A||B preserves participation.", tag = "equivalent")]
            package.is_none_or(|wanted| name == wanted)
                || self
                    .roots
                    .get(name)
                    .is_some_and(|roots| roots.iter().any(|root| resource_roots.contains(root.as_str())))
        };
        let roots: Vec<Utf8PathBuf> = self
            .roots
            .iter()
            .filter(|(name, _)| participating(name))
            .flat_map(|(_, roots)| roots.iter().cloned())
            .collect();
        let declaration_files: Vec<(&Utf8Path, &CfgSet, &str)> = self
            .declaration_files
            .iter()
            .filter(|(name, _)| participating(name))
            .flat_map(|(name, paths)| {
                let cfg = self.cfgs.for_package(name);
                paths.iter().map(move |path| (path.as_path(), cfg, name.as_str()))
            })
            .collect();
        let Scan {
            mut mutants,
            idle,
            skipped,
            mut digests,
            sources,
            evidence_digests,
        } = scan_with_declarations(
            &files,
            &declaration_files,
            &roots,
            selection,
            &self.cfgs,
            &self.exclude_trait_impls,
            &self.resource_dependencies,
            |files| cached_declarations(&self.declaration_cache, files),
            Some(&self.declaration_cache),
            |_worker| Ok(()),
        )?;
        for (absolute, digest) in evidence_digests {
            let relative = placed_under(&self.root, &absolute, "resource evidence")?;
            let _previous = digests.insert(relative, digest);
        }

        // Within a file the diff still has the last word: a changed line usually sits among many
        // that were not touched, and mutating those would report on code the change never went
        // near. A mutant is selected by its whole extent, from the line its site starts on to the
        // one it ends on, so editing an interior line of a multi-line site still selects it.
        if let Some(diff) = self.diff.as_ref() {
            mutants.retain(|mutant| {
                let (start, end) = diff_extent(mutant.line, mutant.end_line);

                diff.touches(&mutant.file, start, end)
            });
        }

        if let Some(patterns) = self.name_patterns.as_ref() {
            retain_name_matches(&mut mutants, patterns);
        }

        if let Some(only) = self.only_mutants.as_ref() {
            mutants.retain(|mutant| only.contains(&mutant.id));
        }

        // Suppression is applied during scanning. Count only the suppressed mutants that remain
        // after the diff, name, and ID filters narrow this run's population.
        let suppressed = suppressed_count(&mutants);

        // A mutant an earlier run already settled takes the verdict that run gave it and stops
        // being work: no ordinal, no shard slot, nothing built for it. It stays in the population,
        // because the score is a claim about the population and not about whichever part of it this
        // run had reason to retry.
        let mut settled_out = 0_usize;

        // #[gamma::skip(cond.always_true, reason = "iterating an empty settled map leaves every mutant unchanged, exactly like taking this fast path")]
        if !self.settled.is_empty() {
            for mutant in &mut mutants {
                if let Some(settled) = self.settled.get(&mutant.id) {
                    mutant.outcome = settled.outcome;
                    mutant.note.clone_from(&settled.compiler_reason);
                    mutant.killed_by = settled
                        .killer
                        .as_ref()
                        .map(|killer| killer.test.clone())
                        .or_else(|| settled.killed_by.clone());
                    mutant.killer = settled.killer.as_ref().map(|killer| crate::model::KillerIdentity {
                        package: killer.package.clone(),
                        target: killer.target.clone(),
                        test: killer.test.clone(),
                    });
                    settled_out = settled_out.saturating_add(1);
                }
            }
        }

        if let Some(exclusions) = exclusions {
            settled_out += exclusions.exclude(&mut mutants);
        }

        // Suppressed and already-settled mutants are kept but never run, so they take no part in
        // sharding: letting them occupy shard slots would make one night's shard cheaper than
        // another for no reason, and would hide how much of the population is actually being
        // exercised.
        let is_live = |mutant: &Mutant| mutant.outcome == Outcome::Pending;
        let before = mutants.iter().filter(|mutant| is_live(mutant)).count();

        if let Some(shard) = self.shard {
            mutants.retain(|mutant| !is_live(mutant) || shard.contains(&mutant.id));
        }

        // Each file shared its own strings as it produced its mutants, but a mutator name and a
        // package name repeat across every file in the workspace. This is the first point that has
        // the whole population, and so the first that can collapse those onto one copy each.
        Interner::default().share(&mut mutants);

        let mut live = 0_usize;

        for mutant in &mut mutants {
            if is_live(mutant) {
                live = live.saturating_add(1);
                *ordinals = ordinals.saturating_add(1);
                mutant.ordinal = *ordinals;
            }
        }

        Ok(Scanned {
            mutants,
            suppressed,
            idle,
            sharded_out: before - live,
            settled_out,
            skipped,
            digests,
            sources,
        })
    }

    /// Turns a scan of the whole workspace into the plan a run works from.
    #[must_use]
    pub fn into_plan(self, scanned: Scanned) -> Plan {
        let mut plan = Plan {
            root: self.root,
            files: self.files,
            mutants: Vec::new(),
            suppressed: 0,
            idle: Vec::new(),
            sharded_out: 0,
            settled_out: 0,
            skipped: Vec::new(),
            digests: HashMap::default(),
            reach: self.reach,
            specs: self.specs,
        };

        plan.absorb(scanned);
        plan.sort();

        plan
    }
}

/// Matches the name as it appears in the plain mutant listing.
fn matches_displayed_name(patterns: &RegexSet, name: &str) -> bool {
    patterns.is_match(&crate::report::encode_controls(name))
}

fn retain_name_matches(mutants: &mut Vec<Mutant>, patterns: &RegexSet) {
    let mut name = String::new();
    mutants.retain(|mutant| {
        name.clear();
        mutant.write_selection_name(&mut name);
        matches_displayed_name(patterns, &name)
    });
}

fn suppressed_count(mutants: &[Mutant]) -> usize {
    mutants.iter().filter(|mutant| mutant.outcome == Outcome::Ignored).count()
}

fn unmatched_exclusion(index: usize, exclusion: &str) -> Error {
    error!(
        "exclude-trait-impls entry {} (`{}`) matched no trait implementations; check the unqualified Rust identifier forming the final written trait-path segment",
        index + 1,
        exclusion
    )
    .usage()
}

/// Reports what each package yielded, once the counts exist.
///
/// Package order follows the files, which are already sorted by path, so the same workspace always
/// reports in the same order. A package that produced no mutants is still named: a crate that
/// silently contributes nothing to a run is worth noticing, and its absence from the list would
/// look like it had simply not been looked at.
fn report_by_package(files: &[TargetFile], mutants: &[Mutant], notify: &mut impl FnMut(&str)) {
    let mut order: Vec<&str> = Vec::new();
    let mut counts: HashMap<&str, (usize, usize)> = HashMap::default();

    for file in files {
        let entry = counts.entry(file.package.as_str()).or_insert_with(|| {
            order.push(file.package.as_str());

            (0, 0)
        });

        entry.0 += 1;
    }

    for mutant in mutants {
        if let Some(entry) = counts.get_mut(&*mutant.package) {
            entry.1 += 1;
        }
    }

    for package in order {
        let (files, mutants) =
        // #[gamma::skip(fallback.unwrap_or_to_default, reason = "The copied tuple type is(usize,usize); unwrap_or((0,0)) and unwrap_or_default() return identical missing values.", tag = "equivalent")]
        counts.get(package).copied().unwrap_or((
        // #[gamma::skip(literal.int_increment, reason = "report_by_package iterates order only after inserting each package into counts, and counts is never removed from. Every counts.get(package) is Some. Each mutated zero is solely inside unused unwrap_or((0,0)), so it changes no count or output.", tag = "equivalent")]
        0,
        // #[gamma::skip(literal.int_increment, reason = "report_by_package iterates order only after inserting each package into counts, and counts is never removed from. Every counts.get(package) is Some. Each mutated zero is solely inside unused unwrap_or((0,0)), so it changes no count or output.", tag = "equivalent")]
        0));

        notify(&format!(
            "{package}, {} in {}",
            crate::report::quantity(mutants, "mutant"),
            crate::report::quantity(files, "file")
        ));
    }
}

/// Turns one parsed file into its mutants, with the suppressions it declares already applied.
fn mutate(
    file: &TargetFile,
    source: &SourceFile,
    selection: &Selection,
    cfgs: &Cfgs,
    defaults: &collect::Defaults,
    exclude_trait_impls: &[String],
) -> Result<Parsed> {
    // Taken from the tree that was parsed for mutants anyway, so knowing which files exist only for
    // tests costs a walk over the top-level items rather than a second parse of everything.
    let cfg = cfgs.for_package(&file.package);
    let declared = modules::declarations(&file.absolute, source.ast(), cfg);

    // Before anything is collected, because a stated value that cannot be honoured is a hint the
    // author believes is working. Reporting it is worth more than the mutants of the file it sits
    // in, and reporting it first means the message is about the attribute rather than about
    // whatever the file happened to yield without it.
    //
    // Checked and collected in one call, which runs the stated-value audit and the numeric/import
    // indexes in a single walk of the syntax tree rather than the two separate ones a standalone
    // `check_stated` followed by `collect_with` would need.
    let candidates = collect::check_stated_and_collect_with(source, selection, cfg, defaults)?;
    let (mut found, trait_impls): (Vec<_>, Vec<_>) = collect::into_mutants_with_traits(source, &file.package, candidates)
        .into_iter()
        .unzip();
    let directives = suppress::directives_for(source, cfg)?;
    suppress::suppress(&mut found, &directives);

    for (mutant, trait_impl) in found.iter_mut().zip(trait_impls) {
        let Some(trait_name) = trait_impl
            .as_ref()
            .filter(|name| exclude_trait_impls.iter().any(|excluded| excluded == name.as_ref()))
        else {
            continue;
        };

        // Source suppression already made an overlapping mutant visible and accounted for it.
        // Configuration changes only otherwise-live matches so the population keeps one ignored
        // entry per mutant.
        if mutant.outcome == Outcome::Pending {
            mutant.outcome = Outcome::Ignored;
            mutant.suppression = Some(Suppression {
                channel: Channel::Config,
                reason: Some(format!("trait implementation `{trait_name}` matched `exclude-trait-impls`")),
                tag: None,
                line: None,
            });
        }
    }

    // Asked here, before the diff and the shard have had their say, because those narrow the
    // population within a file that was scanned in full. A directive whose mutants all fall
    // outside `--in-diff` has not stopped earning its place, and saying so would make every
    // incremental run condemn most of the tree.
    let idle = suppress::idle(&file.path, &found, &directives, selection);

    Ok(Parsed {
        mutants: found,
        idle,
        declared,
        digest: crate::discover::digest(source.text().as_bytes()),
        source: retained_source(source),
    })
}

fn retained_source(source: &SourceFile) -> String {
    if source.has_bom() {
        format!("{}{}", crate::parse::BOM, source.text())
    } else {
        source.text().to_owned()
    }
}

struct TraitImplementations<'cfg> {
    cfg: &'cfg CfgSet,
    names: HashSet<String>,
}

impl TraitImplementations<'_> {
    fn collect(file: &syn::File, cfg: &CfgSet) -> HashSet<String> {
        let mut collector = TraitImplementations {
            cfg,
            names: HashSet::default(),
        };

        collector.visit_file(file);

        collector.names
    }
}

/// Validates workspace-scoped trait exclusions before run-scoped filters narrow the population.
fn validate_trait_exclusions(exclusions: &[String], files: &[TargetFile], cfgs: &Cfgs) -> Result<()> {
    if exclusions.is_empty() {
        return Ok(());
    }

    let mut implementations: HashSet<String> = HashSet::default();

    for file in files {
        match SourceFile::read(&file.absolute) {
            Ok(source) => implementations.extend(TraitImplementations::collect(source.ast(), cfgs.for_package(&file.package))),
            Err(error) if error.is_skippable() => {}
            Err(error) => return Err(error.into()),
        }

        if exclusions.iter().all(|exclusion| implementations.contains(exclusion.as_str())) {
            return Ok(());
        }
    }

    let (index, exclusion) = exclusions
        .iter()
        .enumerate()
        .find(|(_index, exclusion)| !implementations.contains(exclusion.as_str()))
        .expect("nonempty exclusions return early once every exclusion has an implementation");
    Err(unmatched_exclusion(index, exclusion))
}

impl<'ast> Visit<'ast> for TraitImplementations<'_> {
    #[expect(
        clippy::renamed_function_params,
        reason = "`item` identifies the syntax node more clearly than the trait declaration's `i`"
    )]
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if !self.cfg.holds_for(item_attributes(item)) {
            return;
        }

        if let syn::Item::Impl(item) = item
            && let Some((path, _for_token)) = &item.trait_
            && let Some(segment) = path.segments.last()
        {
            let _new = self.names.insert(segment.ident.to_string());
        }

        visit::visit_item(self, item);
    }
}

fn item_attributes(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Const(node) => &node.attrs,
        syn::Item::Enum(node) => &node.attrs,
        syn::Item::ExternCrate(node) => &node.attrs,
        syn::Item::Fn(node) => &node.attrs,
        syn::Item::ForeignMod(node) => &node.attrs,
        syn::Item::Impl(node) => &node.attrs,
        syn::Item::Macro(node) => &node.attrs,
        syn::Item::Mod(node) => &node.attrs,
        syn::Item::Static(node) => &node.attrs,
        syn::Item::Struct(node) => &node.attrs,
        syn::Item::Trait(node) => &node.attrs,
        syn::Item::TraitAlias(node) => &node.attrs,
        syn::Item::Type(node) => &node.attrs,
        syn::Item::Union(node) => &node.attrs,
        syn::Item::Use(node) => &node.attrs,
        _ => &[],
    }
}

/// Reads, parses and mutates every file, returning the population before run-specific filters.
///
/// Parsing is what discovery actually spends its time on, so the files are divided across the
/// available cores. Work is claimed one file at a time rather than in fixed blocks, since files
/// vary enormously in size and a static split leaves the machine waiting on whichever worker drew
/// the largest ones. Results are put back in file order afterwards, so the population does not
/// depend on how the work happened to land.
///
/// It happens in two phases, because one file's mutants depend on what the others declare:
/// `Default::default()` is only worth offering for a type that has a `Default`, and the definition
/// that settles that is usually in a different file. So every file is parsed first, every syntax
/// tree is held, and the index over them is complete before any mutant is emitted.
///
/// A worker keeps the trees it parsed and mutates those same files in the second phase. A syntax
/// tree is not `Send` — `syn` spans carry a handle that only the thread that made them may touch —
/// so the trees cannot be pooled and redistributed. What crosses the barrier between the phases is
/// the index, which is only names. That is also why the two phases share one scope rather than
/// running as two consecutive ones: the trees cannot outlive the thread that built them.
///
/// The barrier's party count is fixed at spawn, so *every* worker must reach both waits on every
/// path, including the ones this code did not plan for. Failures are recorded and fall through;
/// panics are caught, held, and resumed once both waits are behind them.
#[cfg(any(test, feature = "internals"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn scan(
    files: &[&TargetFile],
    declaration_files: &[(&Utf8Path, &CfgSet, &str)],
    roots: &[Utf8PathBuf],
    selection: &Selection,
    cfgs: &Cfgs,
    exclude_trait_impls: &[String],
) -> Result<Scan> {
    scan_with_dependencies(files, declaration_files, roots, selection, cfgs, exclude_trait_impls, &[])
}

fn scan_with_dependencies(
    files: &[&TargetFile],
    declaration_files: &[(&Utf8Path, &CfgSet, &str)],
    roots: &[Utf8PathBuf],
    selection: &Selection,
    cfgs: &Cfgs,
    exclude_trait_impls: &[String],
    resource_dependencies: &[super::resource_dependencies::Dependency],
) -> Result<Scan> {
    scan_with_declarations(
        files,
        declaration_files,
        roots,
        selection,
        cfgs,
        exclude_trait_impls,
        resource_dependencies,
        parse_declarations_parallel,
        None,
        |_worker| Ok(()),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the declaration barrier shares complete mutation and resource evidence context"
)]
fn scan_with_declarations(
    files: &[&TargetFile],
    declaration_files: &[(&Utf8Path, &CfgSet, &str)],
    roots: &[Utf8PathBuf],
    selection: &Selection,
    cfgs: &Cfgs,
    exclude_trait_impls: &[String],
    resource_dependencies: &[super::resource_dependencies::Dependency],
    declarations: impl FnOnce(&[(&Utf8Path, &CfgSet, &str)]) -> Result<Declarations>,
    cache: Option<&DeclarationCache>,
    admit: impl FnMut(usize) -> std::io::Result<()>,
) -> Result<Scan> {
    let selected: HashSet<&Utf8Path> = files.iter().map(|file| file.absolute.as_path()).collect();
    let mut extra_decl_files: Vec<(&Utf8Path, &CfgSet, &str)> = declaration_files
        .iter()
        .copied()
        .filter(|(path, _cfg, _package)| !selected.contains(path))
        .collect();
    extra_decl_files.sort_by(|left, right| left.0.cmp(right.0));
    let Declarations {
        declared: extra_declared,
        skipped: declaration_skips,
        defaults: extra_defaults,
        incomplete_packages,
        named: extra_named,
        digests: evidence_digests,
    } = declarations(&extra_decl_files)?;

    // #[gamma::skip(all, reason = "the worker count is a positive resource bound; changing it either preserves results while changing scheduling or violates that bound")]
    let workers = thread::available_parallelism()
        .unwrap_or(NonZero::<usize>::MIN)
        .min(NonZero::new(files.len()).unwrap_or(NonZero::<usize>::MIN));
    let shared = Shared {
        next: AtomicUsize::new(0),
        partials: Mutex::new(vec![extra_defaults]),
        skipped: Mutex::new(Vec::new()),
        barrier: Barrier::new(workers.get()),
        defaults: OnceLock::new(),
        incomplete_packages: &incomplete_packages,
        named: Mutex::new(extra_named),
        roots,
        resource_dependencies,
        cache,
    };

    let mut collected: Vec<(usize, Parsed)> = {
        let mut collected = Vec::new();
        let mut failure: Option<(usize, Error)> = None;

        for result in run_workers(workers, |_worker| work(files, &shared, selection, cfgs, exclude_trait_impls), admit)? {
            // A panic in a worker is a bug in this crate, not something a user can act on, so it
            // is propagated rather than turned into a diagnostic that blames their code. It can
            // only get here because the worker held it until both barriers were behind it.
            match result {
                Ok(mine) => collected.extend(mine),

                // Several files can be unreadable or unparseable at once, and which worker noticed
                // first is a race. The earliest in file order is reported so the message does not
                // change between runs.
                Err((at, error)) => {
                    retain_first_failure(&mut failure, at, error);
                }
            }
        }

        if let Some((_at, error)) = failure {
            return Err(error);
        }
        collected
    };

    collected.sort_by_key(|(index, _parsed)| *index);

    // A file reachable only through a test-only or inactive module declaration is absent from the
    // production population, whatever it looks like from the inside, and its mutants are dropped
    // rather than reported. A mutated assertion is a broken test, not a gap in one, and inactive
    // code is not built for any test to catch.
    let declared: Vec<(Utf8PathBuf, Vec<modules::Declaration>)> = collected
        .iter()
        .map(|(index, parsed)| {
            let path = files.get(*index).map_or_else(Utf8PathBuf::new, |file| file.absolute.clone());

            (path, parsed.declared.clone())
        })
        .chain(extra_declared)
        .collect();

    // Dependency roots supply proof evidence, not population membership. Only mutation
    // packages may make reachable source live during module-exclusion analysis.
    let mut identities = HashMap::default();
    let mut identity = |path: &Utf8Path| identities.entry(path.to_owned()).or_insert_with(|| modules::identity(path)).clone();
    let population_roots = population_roots(files, declaration_files, roots, &mut identity);
    let excluded = modules::excluded_files_with(&population_roots, &declared, &mut identity);
    let total = collected.iter().map(|(_index, parsed)| parsed.mutants.len()).sum();
    let mut mutants = Vec::with_capacity(total);
    let mut digests: HashMap<Utf8PathBuf, String> = HashMap::default();
    let mut sources: HashMap<Utf8PathBuf, String> = HashMap::default();
    let mut idle = Vec::new();

    for (index, parsed) in collected {
        if files.get(index).is_some_and(|file| excluded.contains(&identity(&file.absolute))) {
            continue;
        }

        let file = files
            .get(index)
            .expect("workers return indices claimed from this immutable file list");
        let _replaced = digests.insert(file.path.clone(), parsed.digest);
        let _replaced = sources.insert(file.path.clone(), parsed.source);
        mutants.extend(parsed.mutants);
        idle.extend(parsed.idle);
    }

    // Keyed by filesystem path rather than by claim order for the same reason the earliest failure
    // is the one
    // reported: which worker claimed which file is a race, and a diagnostic that reorders itself
    // between runs is one nobody can diff. Sorting the selected-file and declaration-only skips
    // together by the same key also makes the list independent of which scan read a file, so
    // narrowing a selection moves a skip between scans without moving it in the report.
    let selected_skips = shared.skipped.into_inner().unwrap_or_else(PoisonError::into_inner);
    let unanalyzable: Vec<(Utf8PathBuf, String)> = selected_skips
        .into_iter()
        .map(|(at, message)| {
            let path = files.get(at).map_or_else(Utf8PathBuf::new, |file| file.absolute.clone());

            (path, message)
        })
        .chain(declaration_skips)
        .collect();

    let unanalyzable = normalized_skips(unanalyzable);

    Ok(Scan {
        mutants,
        idle,
        skipped: unanalyzable.into_iter().map(|(_path, message)| message).collect(),
        digests,
        sources,
        evidence_digests,
    })
}

fn population_roots(
    files: &[&TargetFile],
    declaration_files: &[(&Utf8Path, &CfgSet, &str)],
    roots: &[Utf8PathBuf],
    mut identity: impl FnMut(&Utf8Path) -> Utf8PathBuf,
) -> Vec<Utf8PathBuf> {
    let mutation_packages: HashSet<&str> = files.iter().map(|file| file.package.as_str()).collect();
    let mut identities: HashSet<Utf8PathBuf> = files.iter().map(|file| identity(&file.absolute)).collect();
    identities.extend(
        declaration_files
            .iter()
            .filter(|(_path, _cfg, package)| mutation_packages.contains(package))
            .map(|(path, _cfg, _package)| identity(path)),
    );
    roots.iter().filter(|root| identities.contains(&identity(root))).cloned().collect()
}

fn retain_first_failure(failure: &mut Option<(usize, Error)>, at: usize, error: Error) {
    if failure.as_ref().is_none_or(|(seen, _)|
    // #[gamma::skip(relational.lt_to_le, reason = "retain_first_failure is called only with work failure indexes claimed by one shared AtomicUsize fetch_add(1). Each index is assigned to at most one worker and each worker returns at most one failure; no distinct returned errors can tie at the same index. Changing strict< to<= therefore never changes which failure is retained.", tag = "equivalent")]
    at < *seen)
    {
        *failure = Some((at, error));
    }
}

/// Admits the whole pool before any worker runs, protecting scan barriers sized for that pool.
///
/// Failed or interrupted admission releases every spawned worker without running its task.
fn run_workers<T: Send>(
    workers: NonZero<usize>,
    run: impl Fn(usize) -> T + Sync,
    mut admit: impl FnMut(usize) -> std::io::Result<()>,
) -> Result<Vec<T>> {
    let workers = workers.get();
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        let mut starters = Vec::with_capacity(workers);
        let mut failure = None;
        for worker in 0..workers {
            let run = &run;
            let (start, ready) = mpsc::channel::<bool>();
            let spawned = admit(worker)
                .and_then(|()| thread::Builder::new().spawn_scoped(scope, move || ready.recv().unwrap_or(false).then(|| run(worker))));
            match spawned {
                Ok(handle) => {
                    handles.push(handle);
                    starters.push(start);
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        for start in starters {
            let _delivered = start.send(failure.is_none());
        }
        let results = handles
            .into_iter()
            .filter_map(|handle| handle.join().unwrap_or_else(|payload| resume_unwind(payload)))
            .collect();
        match failure {
            Some(cause) => Err(error!("could not start a discovery worker").caused_by(cause)),
            None => Ok(results),
        }
    })
}

fn diff_extent(line: usize, end_line: usize) -> (u32, u32) {
    let start = u32::try_from(line).unwrap_or(u32::MAX);
    let end = u32::try_from(end_line).unwrap_or(u32::MAX);
    (start, end)
}

const fn next_discovery_index(index: u32) -> u32 {
    index + 1
}

type DeclarationParse = (usize, Result<DeclarationOutcome>);

/// What parsing one declaration-only file yielded: its declarations, or the reason it was skipped.
#[derive(Clone, Debug)]
pub enum DeclarationOutcome {
    /// The file parsed, and declares these modules.
    Declared(
        Utf8PathBuf,
        Vec<modules::Declaration>,
        Box<collect::Defaults>,
        Vec<module_identities::Edge>,
        String,
    ),

    /// The file could not be analyzed, and this diagnostic names it and says why.
    Skipped(Utf8PathBuf, String),
}

// Parsing and digest validation stay outside the lock. Only complete outcomes are published,
// so poison recovery cannot expose a partially updated declaration entry.
type DeclarationCache = Mutex<HashMap<(Utf8PathBuf, String), DeclarationOutcome>>;

#[ohno::error]
#[display("source `{path}` no longer matches cached declaration evidence")]
struct SourceChanged {
    path: Utf8PathBuf,
}

fn cached_declarations(cache: &DeclarationCache, files: &[(&Utf8Path, &CfgSet, &str)]) -> Result<Declarations> {
    cached_declarations_with(cache, files, parse_declarations_of)
}

fn cached_declarations_with(
    cache: &DeclarationCache,
    files: &[(&Utf8Path, &CfgSet, &str)],
    parse: impl Fn(&Utf8Path, &CfgSet) -> Result<DeclarationOutcome> + Sync,
) -> Result<Declarations> {
    parse_declarations_with_workers(
        files,
        thread::available_parallelism,
        |path, cfg, package| {
            let key = (path.to_owned(), package.to_owned());
            let cached = cache.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned();
            if let Some(outcome) = cached {
                return Ok(outcome);
            }
            let outcome = parse(path, cfg)?;
            if matches!(outcome, DeclarationOutcome::Declared(..)) {
                let stored = outcome.clone();
                let _previous = cache.lock().unwrap_or_else(PoisonError::into_inner).insert(key, stored);
            }
            Ok(outcome)
        },
        |_| Ok(()),
    )
}

/// Declarations gathered from files outside the selection, with the ones that could not be read.
#[derive(Debug)]
pub struct Declarations {
    pub digests: HashMap<Utf8PathBuf, String>,
    named: Vec<(Utf8PathBuf, Vec<module_identities::Edge>)>,
    declared: Vec<(Utf8PathBuf, Vec<modules::Declaration>)>,
    skipped: Vec<(Utf8PathBuf, String)>,
    defaults: HashMap<String, collect::Defaults>,
    incomplete_packages: HashSet<String>,
}

/// Parses declaration-only files with bounded parallelism.
///
/// Each file supplies module declarations and package `Default` evidence, but no mutants.
/// The parallelism is bounded by `available_parallelism` to avoid exceeding system thread limits.
/// Results are returned in filesystem-path order.
///
/// A file this tool cannot analyze but `rustc` can build is recorded as a skip rather than a
/// failure, exactly as the selected-file scan records it. Otherwise narrowing a selection would
/// move such a file from the mutating scan to this declaration-only scan and turn a partial
/// measurement of an otherwise valid workspace into a failed run, without a line of the workspace
/// having changed. Its declarations are lost with it, so a module only that file declares is
/// treated as absent — the same shape as the file having been unreadable to a selection that never
/// mentioned it.
///
/// # Errors
///
/// Returns the first non-skippable file-read or parse error encountered, in path order.
fn parse_declarations_parallel(files: &[(&Utf8Path, &CfgSet, &str)]) -> Result<Declarations> {
    parse_declarations_with_parallelism(files, thread::available_parallelism)
}

fn parse_declarations_with_parallelism(
    files: &[(&Utf8Path, &CfgSet, &str)],
    parallelism: impl FnOnce() -> std::io::Result<NonZero<usize>>,
) -> Result<Declarations> {
    parse_declarations_with_parser(files, parallelism, parse_declarations_of)
}

pub fn parse_declarations_with_parser(
    files: &[(&Utf8Path, &CfgSet, &str)],
    parallelism: impl FnOnce() -> std::io::Result<NonZero<usize>>,
    parse: impl Fn(&Utf8Path, &CfgSet) -> Result<DeclarationOutcome> + Sync,
) -> Result<Declarations> {
    parse_declarations_with_workers(files, parallelism, |path, cfg, _package| parse(path, cfg), |_| Ok(()))
}

/// Reports admission before each spawn, without requiring parser callbacks to rendezvous.
fn parse_declarations_with_workers(
    files: &[(&Utf8Path, &CfgSet, &str)],
    parallelism: impl FnOnce() -> std::io::Result<NonZero<usize>>,
    parse: impl Fn(&Utf8Path, &CfgSet, &str) -> Result<DeclarationOutcome> + Sync,
    admit: impl FnMut(usize) -> std::io::Result<()>,
) -> Result<Declarations> {
    if files.is_empty() {
        return Ok(Declarations {
            digests: HashMap::default(),
            named: Vec::new(),
            declared: Vec::new(),
            skipped: Vec::new(),
            defaults: HashMap::default(),
            incomplete_packages: HashSet::default(),
        });
    }

    let workers =
    // #[gamma::skip(fallback.map_or_to_default, reason = "CPU-query failure fallback1->0 changes workers from1 to0 for nonempty files. Both satisfy workers<=1 and use identical sequential enumerate/parse branch; workers is never read again in that branch. Empty files return before the query. No spawn, parse, result or error changes.", tag = "equivalent")]
    parallelism().map_or(
    // #[gamma::skip(literal.int_decrement, reason = "CPU-query failure fallback1->0 changes workers from1 to0 for nonempty files. Both satisfy workers<=1 and use identical sequential enumerate/parse branch; workers is never read again in that branch. Empty files return before the query. No spawn, parse, result or error changes.", tag = "equivalent")]
    1, NonZero::get).min(files.len());

    let results: Vec<DeclarationParse> = if workers <= 1 {
        let mut results = Vec::with_capacity(files.len());

        for (index, &(path, cfg, package)) in files.iter().enumerate() {
            results.push((index, parse(path, cfg, package)));
        }

        results
    } else {
        let next = AtomicUsize::new(0);

        run_workers(
            NonZero::new(workers).expect("the parallel declaration branch requires more than one worker"),
            |_worker| {
                let mut mine = Vec::new();

                loop {
                    // #[gamma::skip(literal.int_decrement, tag = "outofmemory", reason = "a zero atomic increment repeatedly parses and accumulates the same file")]
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(path, cfg, package)) = files.get(index) else {
                        // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "workers must exit after exhausting the finite file list")]
                        break;
                    };

                    mine.push((index, parse(path, cfg, package)));
                }

                mine
            },
            admit,
        )?
        .into_iter()
        .flatten()
        .collect()
    };

    gather_declarations(files, results)
}

fn gather_declarations(files: &[(&Utf8Path, &CfgSet, &str)], mut results: Vec<DeclarationParse>) -> Result<Declarations> {
    results.sort_by_key(|(index, _result)| *index);
    // Check for errors after restoring input order, so scheduling cannot choose the diagnostic.
    let mut gathered = Declarations {
        digests: HashMap::default(),
        named: Vec::new(),
        declared: Vec::with_capacity(results.len()),
        skipped: Vec::new(),
        defaults: HashMap::default(),
        incomplete_packages: HashSet::default(),
    };

    for (index, result) in results {
        let (_, _, package) = files[index];
        match result? {
            DeclarationOutcome::Declared(path, declarations, defaults, named, digest) => {
                let _previous = gathered.digests.insert(path.clone(), digest);
                gathered.named.push((path.clone(), named));
                gathered.declared.push((path, declarations));
                gathered.defaults.entry(package.to_owned()).or_default().absorb(*defaults);
            }
            DeclarationOutcome::Skipped(path, message) => {
                gathered.skipped.push((path, message));
                let _inserted = gathered.incomplete_packages.insert(package.to_owned());
            }
        }
    }

    // Declaration consumers use path order, independent of how the caller ordered its pairs.
    gathered.declared.sort_by(|left, right| left.0.cmp(&right.0));
    gathered.skipped.sort_by(|left, right| left.0.cmp(&right.0));

    Ok(gathered)
}

/// Reads one declaration-only file, turning a skippable failure into a named skip.
pub fn parse_declarations_of(path: &Utf8Path, cfg: &CfgSet) -> Result<DeclarationOutcome> {
    parse_declarations_with(path, cfg, module_identities::declarations)
}

fn parse_declarations_with(
    path: &Utf8Path,
    cfg: &CfgSet,
    declarations: impl FnOnce(&Utf8Path, &syn::File, &CfgSet) -> Result<Vec<module_identities::Edge>>,
) -> Result<DeclarationOutcome> {
    match SourceFile::read(path) {
        Ok(source) => declaration_of_source(path, &source, cfg, declarations),

        Err(error) if error.is_skippable() => Ok(DeclarationOutcome::Skipped(path.to_owned(), error.to_string())),

        Err(error) => Err(error.into()),
    }
}

fn declaration_of_source(
    path: &Utf8Path,
    source: &SourceFile,
    cfg: &CfgSet,
    declarations: impl FnOnce(&Utf8Path, &syn::File, &CfgSet) -> Result<Vec<module_identities::Edge>>,
) -> Result<DeclarationOutcome> {
    Ok(DeclarationOutcome::Declared(
        path.to_owned(),
        modules::declarations(path, source.ast(), cfg),
        Box::new(collect::Defaults::of_source_in(source.ast(), cfg, path.as_str())),
        declarations(path, source.ast(), cfg)?,
        crate::discover::digest(source.text().as_bytes()),
    ))
}

/// What parsing and mutating a set of files produced before population filters.
#[derive(Debug)]
pub struct Scan {
    pub evidence_digests: HashMap<Utf8PathBuf, String>,
    pub mutants: Vec<Mutant>,
    idle: Vec<suppress::Idle>,
    pub skipped: Vec<String>,
    pub digests: HashMap<Utf8PathBuf, String>,
    pub sources: HashMap<Utf8PathBuf, String>,
}

/// Everything the workers of one scan share, so that adding a channel does not widen every
/// signature between here and the loop that uses it.
struct Shared<'a> {
    cache: Option<&'a DeclarationCache>,
    resource_dependencies: &'a [super::resource_dependencies::Dependency],
    named: Mutex<Vec<(Utf8PathBuf, Vec<module_identities::Edge>)>>,
    roots: &'a [Utf8PathBuf],
    /// The next file index to claim, so work is taken one file at a time rather than in blocks.
    next: AtomicUsize,

    /// Each worker's package indexes of what the files it parsed declare, merged by the leader.
    partials: Mutex<Vec<HashMap<String, collect::Defaults>>>,

    /// Files stepped over, each with the index that orders it and the diagnostic that names it.
    skipped: Mutex<Vec<(usize, String)>>,

    /// Where every worker meets between the two phases, since one file's mutants depend on what the
    /// others declare.
    barrier: Barrier,

    /// The merged package indexes, set once by the leader and read by all of them.
    defaults: OnceLock<HashMap<String, collect::Defaults>>,

    /// Packages with an unanalyzable declaration-only file cannot supply negative evidence.
    incomplete_packages: &'a HashSet<String>,
}

impl Shared<'_> {
    fn merged_defaults(&self, files: &[&TargetFile]) -> HashMap<String, collect::Defaults> {
        let mut merged: HashMap<String, collect::Defaults> = HashMap::default();
        for partial in self.partials.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            for (package, index) in partial {
                merged.entry(package).or_default().absorb(index);
            }
        }
        for (at, _message) in self.skipped.lock().unwrap_or_else(PoisonError::into_inner).iter() {
            if let Some(index) = files.get(*at).and_then(|file| merged.get_mut(&file.package)) {
                index.mark_incomplete();
            }
        }
        for package in self.incomplete_packages {
            if let Some(index) = merged.get_mut(package) {
                index.mark_incomplete();
            }
        }
        let layouts = module_identities::layouts(self.roots, &self.named.lock().unwrap_or_else(PoisonError::into_inner));
        let mut resources = collect::Defaults::default();
        for index in merged.values() {
            resources.extend_resource_evidence(index);
        }
        for index in merged.values_mut() {
            index.extend_resource_evidence(&resources);
            index.bind_sources(&layouts);
            index.bind_resource_dependencies(self.resource_dependencies);
        }
        for file in files {
            if let Some(index) = merged.get_mut(&file.package) {
                index.alias_source(file.absolute.as_str(), file.path.as_str());
            }
        }
        merged
    }
}

fn selected_declarations(
    file: &TargetFile,
    source: &SourceFile,
    cfg: &CfgSet,
    cache: Option<&DeclarationCache>,
) -> Result<DeclarationOutcome> {
    let key = (file.absolute.clone(), file.package.clone());
    let cached = cache.and_then(|cache| cache.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned());
    if let Some(DeclarationOutcome::Declared(_, _, _, _, digest)) = &cached {
        return if *digest == crate::discover::digest(source.text().as_bytes()) {
            Ok(cached.expect("the enclosing pattern matched a cached declared outcome"))
        } else {
            Err(error!("source `{}` changed during discovery; retry the campaign", file.path)
                .caused_by(SourceChanged::new(file.path.clone())))
        };
    }
    let outcome = declaration_of_source(&file.absolute, source, cfg, module_identities::declarations)?;
    if let Some(cache) = cache {
        let stored = outcome.clone();
        let _previous = cache.lock().unwrap_or_else(PoisonError::into_inner).insert(key, stored);
    }
    Ok(outcome)
}

/// One survey worker: parses whatever files it can claim, then mutates the ones it parsed.
///
/// Split out of `scan` because it is the whole of a worker's life and reads better whole, and
/// because the barrier discipline it implements is the point of the function rather than a detail
/// of the loop that spawns it.
///
/// The `usize` in the error is the index of the offending file, so `scan` can report the earliest
/// in file order rather than whichever worker happened to notice first.
// #[gamma::skip(all, reason = "parallel discovery aggregation is covered by deterministic single- and multi-worker plan equality; deleting an individual merge changes only resource scheduling under the mutation harness")]
fn work(
    files: &[&TargetFile],
    shared: &Shared<'_>,
    selection: &Selection,
    cfgs: &Cfgs,
    exclude_trait_impls: &[String],
) -> Result<Vec<(usize, Parsed)>, (usize, Error)> {
    let Shared {
        next,
        partials,
        skipped,
        barrier,
        defaults,
        named,
        ..
    } = shared;

    let mut mine: Vec<(usize, SourceFile)> = Vec::new();
    let mut indexes: HashMap<String, collect::Defaults> = HashMap::default();
    let mut failure: Option<(usize, Error)> = None;

    // Phase one is guarded because the two waits below are not optional. `Barrier` has a fixed party
    // count and no poisoning, so a worker that unwound past them would leave every other worker
    // blocked in `wait` forever, `thread::scope` blocked joining those workers, and the panic that
    // should have been re-raised never raised at all — a silent hang, after the run has already paid
    // for discovery. The read-failure path below takes the same shape for the same reason; this is
    // that discipline extended to the failures the code cannot see coming.
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        loop {
            // #[gamma::skip(literal.int_decrement, reason = "a zero fetch increment makes every worker repeatedly parse the same file and grow memory without bound")]
            let at = next.fetch_add(1, Ordering::Relaxed);
            // #[gamma::skip(loop.break_to_continue, reason = "continuing after the work index is exhausted spins forever at the end of the file list")]
            let Some(file) = files.get(at) else { break };

            #[cfg(test)]
            #[cfg(not(miri))]
            tests::panic_probe(&file.path);

            match SourceFile::read(&file.absolute) {
                Ok(mut source) => {
                    // Report paths relative to the workspace root; that is what a user can act on
                    // and what a suppression or an expectation is keyed by.
                    source.set_path(file.path.clone());
                    let cfg = cfgs.for_package(&file.package);
                    let (defaults, declarations) = match selected_declarations(file, &source, cfg, shared.cache) {
                        Ok(outcome) => {
                            let DeclarationOutcome::Declared(_, _, defaults, declarations, _) = outcome else {
                                unreachable!("declaration_of_source receives a successfully parsed source");
                            };
                            (*defaults, declarations)
                        }
                        Err(error) => {
                            failure = Some((at, error));
                            break;
                        }
                    };
                    named
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((file.absolute.clone(), declarations));
                    indexes.entry(file.package.clone()).or_default().absorb(defaults);
                    mine.push((at, source));
                }

                // A file this tool cannot analyze but `rustc` can build is not a reason to
                // refuse the workspace; the rest of it is still worth measuring, and the file is
                // named so the score is read knowing what is missing from it. Every other read
                // failure stops the run, because it says the tree is not what it claims to be.
                Err(error) if error.is_skippable() => {
                    skipped.lock().unwrap_or_else(PoisonError::into_inner).push((at, error.to_string()));
                }

                Err(error) => {
                    failure = Some((at, error.into()));
                    break;
                }
            }
        }
    }))
    .err();

    partials
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(mem::take(&mut indexes));

    // Guarded for the same reason, and more urgently: the leader has one more wait to reach, and it
    // is the only thread that can release the others.
    // #[gamma::skip(cond.always_true, reason = "if every released worker enters, the mutex drain still lets exactly one consume all partials and OnceLock still accepts exactly one merged value")]
    let merged = if barrier.wait().is_leader() {
        catch_unwind(AssertUnwindSafe(|| {
            let _first = defaults.set(shared.merged_defaults(files));
        }))
        .err()
    } else {
        None
    };

    let _released = barrier.wait();

    // Nobody can be left waiting now, so the panic goes back to being a panic and reaches the `join`
    // in `scan`, which is where a bug in this crate belongs.
    if let Some(payload) = unwound.or(merged) {
        resume_unwind(payload);
    }

    if let Some(failed) = failure {
        return Err(failed);
    }

    with_merged_defaults(defaults, |defaults| {
        let mut parsed = Vec::with_capacity(mine.len());

        for (at, source) in &mine {
            let Some(file) = files.get(*at) else { continue };

            let defaults = defaults
                .get(&file.package)
                .expect("phase one indexes the package of every source retained in this worker");

            match mutate(file, source, selection, cfgs, defaults, exclude_trait_impls) {
                Ok(one) => parsed.push((*at, one)),
                Err(error) => return Err((*at, error)),
            }
        }

        Ok(parsed)
    })
}

// Unset only while the leader resumes a merge panic that will reach `join`.
#[cfg_attr(coverage_nightly, coverage(off))]
fn with_merged_defaults(
    defaults: &OnceLock<HashMap<String, collect::Defaults>>,
    mutate: impl FnOnce(&HashMap<String, collect::Defaults>) -> Result<Vec<(usize, Parsed)>, (usize, Error)>,
) -> Result<Vec<(usize, Parsed)>, (usize, Error)> {
    match defaults.get() {
        Some(defaults) => mutate(defaults),
        None => Ok(Vec::new()),
    }
}

struct Parsed {
    mutants: Vec<Mutant>,
    idle: Vec<suppress::Idle>,
    declared: Vec<modules::Declaration>,

    /// A digest of the exact bytes this file's mutants were derived from.
    digest: String,
    source: String,
}

fn sort_paths(paths: &mut [Utf8PathBuf]) {
    paths.sort();
}

fn sort_target_files(files: &mut [TargetFile]) {
    files.sort_by(|left, right| left.path.cmp(&right.path));
}

fn normalize_file_lists(declaration_files: &mut HashMap<String, Vec<Utf8PathBuf>>, exclusion_files: &mut [TargetFile]) {
    for paths in declaration_files.values_mut() {
        sort_paths(paths);
    }

    sort_target_files(exclusion_files);
}

fn normalized_skips(mut skips: Vec<(Utf8PathBuf, String)>) -> Vec<(Utf8PathBuf, String)> {
    skips.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    skips.dedup();
    skips
}

/// Drains a set into the sorted vector the survey stores, so two scans agree on order.
fn sorted<T: Ord + core::hash::Hash>(values: HashSet<T>) -> Vec<T> {
    let mut ordered: Vec<T> = values.into_iter().collect();

    ordered.sort_unstable();
    ordered
}

/// Works out which workspace packages each workspace package can reach.
///
/// Built from the declared dependencies rather than from a resolved graph, so it costs nothing
/// beyond the metadata already loaded. Dependencies of every kind count, including dev: an
/// integration test links its package's dev-dependencies, and being over-inclusive here can only
/// cost time, never correctness — the reverse would silently skip a test that really does reach the
/// mutated code and turn a survivor into a false clean bill of health.
///
/// This graph remains workspace-only, including when metadata contains external packages.
/// A registry dependency cannot lead back into the workspace and can be
/// ignored, but a *path* dependency outside the workspace can: `app -> facade -> core` is a real
/// chain that this graph cannot see. Rather than skip a test binary that does reach the mutated
/// code, a package with such a dependency reaches everything — and so does every package that can
/// reach it, which is both the same fail-open argument and what keeps a dependency's reach set a
/// subset of its dependent's, the property [`stages`](super::stages) sorts on.
///
/// Members are assigned integer IDs so graph traversal avoids allocating package names.
///
/// Reachability itself is computed once for the whole graph rather than once per starting package:
/// [`reachable_ids`] collapses the graph into strongly connected components and gives each
/// component's closure a single bitset, built in one bottom-up pass over the condensation instead
/// of a fresh breadth-first search per member. A workspace of `n` packages and `e` dependency edges
/// used to cost `O(n * (n + e))`; collapsing first costs `O(n + e)` to find the components and
/// `O(c^2 / 64)` words to union their closures, where `c <= n` is the component count — a real
/// saving whenever `c` is smaller than `n`, and never worse, since a graph with no cycles has
/// `c == n` and the bitset union pass still costs only `O(n^2 / 64)` words rather than `O(n^2)`
/// pointer-chasing queue operations.
fn reachable(metadata: &Metadata) -> HashMap<String, HashSet<String>> {
    let member_packages: Vec<&str> = metadata.workspace_packages().iter().map(|p| p.name.as_str()).collect();
    let member_count = member_packages.len();

    let name_to_id: HashMap<&str, usize> = member_packages.iter().enumerate().map(|(id, name)| (*name, id)).collect();

    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); member_count];
    let mut opaque: Vec<bool> = vec![false; member_count];

    for package in metadata.workspace_packages() {
        let &src_id = name_to_id
            .get(package.name.as_str())
            .expect("name_to_id was built from these immutable workspace packages");

        for dependency in &package.dependencies {
            if let Some(&dst_id) = name_to_id.get(dependency.name.as_str()) {
                edges[src_id].push(dst_id);
            } else if dependency.path.is_some() {
                opaque[src_id] = true;
            }
        }
    }

    reachable_ids(&edges, &opaque)
        .into_iter()
        .enumerate()
        .map(|(id, reached)| {
            let reachable_set: HashSet<String> = reached
                .into_iter()
                .map(|reached_id| member_packages[reached_id].to_owned())
                .collect();

            (member_packages[id].to_owned(), reachable_set)
        })
        .collect()
}

/// A fixed-size, word-packed set of small integers.
///
/// Used to hold one strongly connected component's reach set: a workspace has too few members to
/// justify pulling in a bitset crate, but the closures computed below are unioned often enough that
/// per-word operations matter more than the allocation they would need to avoid.
#[derive(Clone)]
struct Bitset {
    words: Vec<u64>,
}

impl Bitset {
    fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
        }
    }

    fn set(&mut self, index: usize) {
        self.words[index / 64] |= 1 << (index % 64);
    }

    /// Unions another set's bits into this one.
    fn or_with(&mut self, other: &Self) {
        for (word, other_word) in self.words.iter_mut().zip(&other.words) {
            *word |= *other_word;
        }
    }

    fn iter_set(&self) -> Vec<usize> {
        let mut out = Vec::new();

        for (word_index, word) in self.words.iter().enumerate() {
            let mut remaining = *word;

            while remaining != 0 {
                let bit = remaining.trailing_zeros();
                out.push(word_index * 64 + usize::try_from(bit).expect("trailing_zeros is at most 63, which fits every supported usize"));
                // #[gamma::skip(all, reason = "this identity must clear one set bit per iteration; these mutations retain or grow the bits and allocate output until OOM")]
                remaining &= remaining - 1;
            }
        }

        out
    }
}

/// One call frame of the iterative Tarjan walk, replacing the recursive call [`strongly_connected_components`]
/// would otherwise need one stack frame per node for.
///
/// A workspace's dependency graph can have a long linear chain (`a -> b -> c -> ...`), and a
/// recursive implementation would need one native stack frame per link in it. Driving the descent
/// through an explicit stack removes that risk entirely, at the cost of tracking, per node
/// currently open, which of its edges has already been followed.
struct Frame {
    node: usize,
    edge_at: usize,
}

/// Collapses a directed graph into its strongly connected components, using Tarjan's algorithm.
///
/// Returns each node's component id. Components are numbered in the order they finish (are fully
/// popped off Tarjan's stack), which guarantees that every edge crossing from component `c` to a
/// different component `d` satisfies `d < c`: nothing a component points to can finish, and so be
/// numbered, after it does. [`reachable_ids`] relies on this to compute every component's closure
/// in one forward pass over increasing ids, without a separate topological sort.
fn strongly_connected_components(edges: &[Vec<usize>]) -> Vec<usize> {
    let node_count = edges.len();
    let mut index_of: Vec<Option<u32>> = vec![None; node_count];
    let mut low_link: Vec<u32> = vec![0; node_count];
    let mut on_stack: Vec<bool> = vec![false; node_count];
    let mut comp_of: Vec<usize> = vec![usize::MAX; node_count];
    let mut stack: Vec<usize> = Vec::new();
    // #[gamma::skip(literal.int_increment, reason = "Tarjan discovery indices are compared only for order and equality, so translating every index by one is observationally identical")]
    let mut next_index: u32 = 0;
    // #[gamma::skip(literal.int_increment, reason = "component identifiers are internal labels, so starting at one merely leaves an unused zero component without changing reachability")]
    let mut next_component: usize = 0;

    for start in 0..node_count {
        if index_of[start].is_some() {
            continue;
        }

        let mut call_stack: Vec<Frame> = vec![Frame { node: start, edge_at: 0 }];
        index_of[start] = Some(next_index);
        low_link[start] = next_index;
        // #[gamma::skip(literal.int_increment, reason = "Tarjan discovery indices are compared only for order and equality, so using consecutive even indices is observationally identical")]
        next_index += 1;
        stack.push(start);
        on_stack[start] = true;

        let mut previous_frame = None;
        while let Some(frame) = call_stack.last_mut() {
            let position = (frame.node, frame.edge_at);
            assert_ne!(
                previous_frame,
                Some(position),
                "each Tarjan iteration must consume an edge or change the active node"
            );

            // #[gamma::skip(stmt.delete_assign, reason = "This assignment only records the progress assertion's previous frame. On every valid traversal the edge cursor or active frame advances; clearing this guard cannot change the SCC algorithm without a second fault.", tag = "equivalent")]
            previous_frame =
            // #[gamma::skip(option.some_to_none, reason = "This assignment only records the progress assertion's previous frame. On every valid traversal the edge cursor or active frame advances; clearing this guard cannot change the SCC algorithm without a second fault.", tag = "equivalent")]
            Some(position);
            let node = frame.node;

            if frame.edge_at < edges[node].len() {
                let neighbor = edges[node][frame.edge_at];
                frame.edge_at += 1;

                if let Some(neighbor_index) = index_of[neighbor] {
                    if on_stack[neighbor] {
                        low_link[node] = low_link[node].min(neighbor_index);
                    }
                } else {
                    index_of[neighbor] = Some(next_index);
                    low_link[neighbor] = next_index;
                    next_index = next_discovery_index(
                        // #[gamma::skip(expr.increment, reason = "Discovery labels are used only for relative order/equality, so spacing them by two preserves SCCs until u32 overflow. A distinguishing graph requires over two billion discoveries; allocating that unsafe workload is not a legitimate unit test.", tag = "resource-boundary")]
                        next_index,
                    );
                    stack.push(neighbor);
                    on_stack[neighbor] = true;
                    call_stack.push(Frame {
                        node: neighbor,
                        edge_at: 0,
                    });
                }
            } else {
                call_stack.pop();

                // Guarded by pushing `start` above and never popping below it in this loop, so a
                // parent frame is always here to read the child's finished low-link from.
                if let Some(parent) = call_stack.last() {
                    low_link[parent.node] = low_link[parent.node].min(low_link[node]);
                }

                if low_link[node] == index_of[node].expect("just indexed above, on the way in") {
                    loop {
                        let member = stack.pop().expect("root of this component pushed before this loop started");
                        on_stack[member] = false;
                        comp_of[member] = next_component;

                        if member == node {
                            break;
                        }
                    }

                    // #[gamma::skip(literal.int_increment, reason = "gaps between internal component labels add only unused closure slots and do not change the represented reachability")]
                    next_component += 1;
                }
            }
        }
    }

    comp_of
}

/// The pure graph half of [`reachable`]: every node's id-keyed reachable set, from an edge list and
/// an opaque flag per node.
///
/// Split out from [`reachable`] so the graph algorithm can be tested directly against small,
/// hand-built and randomized graphs, without needing a real `cargo_metadata::Metadata` to drive it.
fn reachable_ids(edges: &[Vec<usize>], opaque: &[bool]) -> Vec<HashSet<usize>> {
    let node_count = edges.len();
    let comp_of = strongly_connected_components(edges);
    // #[gamma::skip(literal.int_increment, reason = "one extra component is an unused trailing closure slot and cannot be reached by any node")]
    let component_count = comp_of.iter().copied().max().map_or(0, |max| max + 1);

    let mut comp_edges: Vec<HashSet<usize>> = vec![HashSet::default(); component_count];
    let mut comp_opaque: Vec<bool> = vec![false; component_count];
    let mut comp_members: Vec<Vec<usize>> = vec![Vec::new(); component_count];

    for node in 0..node_count {
        let comp = comp_of[node];
        comp_members[comp].push(node);

        if opaque[node] {
            comp_opaque[comp] = true;
        }

        for &neighbor in &edges[node] {
            let neighbor_comp = comp_of[neighbor];

            if neighbor_comp != comp {
                let _added = comp_edges[comp].insert(neighbor_comp);
            }
        }
    }

    // Every component's own closure over components: itself, plus every successor's closure. Built
    // in increasing id order, which the finish-order numbering above guarantees is also a
    // reachability order — by the time `comp` is processed, everything smaller it points to already
    // has its own finished closure to union in.
    let mut comp_closure: Vec<Bitset> = Vec::with_capacity(component_count);

    for (comp, successors) in comp_edges.iter().enumerate() {
        let mut closure = Bitset::new(component_count);
        closure.set(comp);

        for &successor in successors {
            let successor_closure = comp_closure[successor].clone();
            closure.or_with(&successor_closure);
        }

        comp_closure.push(closure);
    }

    // A component reaches everything once any component in its own closure is opaque: the missing
    // edges that make a component's own graph incomplete make it impossible to prove it does *not*
    // reach a package, and the same is true of anything that can reach that component.
    let all_nodes: HashSet<usize> = (0..node_count).collect();
    let effective_opaque: Vec<bool> = (0..component_count)
        .map(|comp| comp_closure[comp].iter_set().into_iter().any(|reached| comp_opaque[reached]))
        .collect();

    (0..node_count)
        .map(|node| {
            let comp = comp_of[node];

            if effective_opaque[comp] {
                all_nodes.clone()
            } else {
                comp_closure[comp]
                    .iter_set()
                    .into_iter()
                    .flat_map(|reached_comp| comp_members[reached_comp].iter().copied())
                    .collect()
            }
        })
        .collect()
}

/// Works out which configuration predicates hold for each package of the workspace.
///
/// Asking `rustc` is one process for the whole run, and the feature closure is arithmetic over
/// metadata that has already been loaded, so this is cheap enough to do unconditionally.
///
/// The predicates describe the build cargo will run rather than a bare host compile: its target,
/// its profile's `debug_assertions` and whatever `--cfg` its flags carry all decide which code is
/// compiled, and evaluating a different build would classify code the compiler does see as absent
/// and drop its mutants.
///
/// A `rustc` that cannot be run, or a build no single set of predicates describes, leaves every set
/// unconditional, which is exactly how the tool behaved before it evaluated predicates at all:
/// nothing is stripped, and a user on an unusual toolchain gets a noisier report rather than a
/// failed run.
#[cfg_attr(coverage_nightly, coverage(off))]
fn configuration(root: &Utf8Path, cargo: &CargoOptions, enabled: &HashMap<String, Vec<String>>) -> Cfgs {
    let build = cargo.cfg_build(root);
    configuration_with(&build, enabled, crate::cfg::for_build)
}

fn configuration_with(
    build: &crate::cfg::Build,
    enabled: &HashMap<String, Vec<String>>,
    probe: impl FnOnce(&crate::cfg::Build) -> Result<crate::cfg::CfgSet>,
) -> Cfgs {
    let Ok(target) = probe(build) else {
        return Cfgs::unconditional();
    };

    Cfgs::new(&target, enabled)
}

/// Places a package's source file relative to the workspace root, refusing one that lies outside it.
///
/// `Utf8Path::join` with an absolute argument replaces the base, so an absolute `TargetFile::path`
/// bypasses every containment check in the filesystem layer and the write lands in the user's real
/// source tree rather than the scratch copy. Cargo accepts a member outside the root when the member
/// names its workspace, so this is reachable, and it is refused rather than repaired into a path
/// that means something else.
///
/// # Errors
///
/// Returns an error if `absolute` is not under `root`.
fn placed_under(root: &Utf8Path, absolute: &Utf8Path, package: &str) -> Result<Utf8PathBuf> {
    let Ok(inside) = absolute.strip_prefix(root) else {
        return Err(error!(
            "package `{package}` has the source file `{absolute}`, which lies outside the workspace root `{root}`; \
             gamma cannot mutate a file it cannot place inside its scratch copy"
        ));
    };

    Ok(Utf8PathBuf::from(normalize_separators(inside.as_str())))
}

/// Module targets from the declaration inventory, if the inventory provides complete evidence.
fn declared_module_targets(
    declaration_files: &HashMap<String, Vec<Utf8PathBuf>>,
    roots: &HashMap<String, Vec<Utf8PathBuf>>,
    cfgs: &Cfgs,
) -> Result<HashSet<Utf8PathBuf>> {
    let files: Vec<(&Utf8Path, &CfgSet, &str)> = declaration_files
        .iter()
        .flat_map(|(package, paths)| {
            let cfg = cfgs.for_package(package);
            paths.iter().map(move |path| (path.as_path(), cfg, package.as_str()))
        })
        .collect();

    let roots: Vec<_> = roots.values().flatten().cloned().collect();
    module_targets_from(
        &roots,
        &parse_declarations_with_parser(&files, thread::available_parallelism, parse_declarations_for_ownership)?,
    )
}

fn parse_declarations_for_ownership(path: &Utf8Path, cfg: &CfgSet) -> Result<DeclarationOutcome> {
    parse_declarations_with(path, cfg, ownership_edges)
}

fn ownership_edges(path: &Utf8Path, ast: &syn::File, cfg: &CfgSet) -> Result<Vec<module_identities::Edge>> {
    if modules::has_conditional_path(&ast.items) {
        return Err(error!(
            "cannot prove that a standalone Rust diff path is unowned: `{}` has a module with a conditional `#[path]` that gamma cannot resolve",
            encode_controls(path.as_str())
        )
        .usage());
    }

    if let Some(module) = modules::block_local_module(ast) {
        return Err(error!(
            "cannot prove that a standalone Rust diff path is unowned: `{}` declares `mod {module};` inside a block; \
             gamma cannot resolve its source path there",
            encode_controls(path.as_str())
        )
        .usage());
    }

    if modules::has_include(ast) {
        return Err(error!(
            "cannot prove that a standalone Rust diff path is unowned: `{}` uses `include!`, whose source path gamma does not resolve",
            encode_controls(path.as_str())
        )
        .usage());
    }

    module_identities::declarations(path, ast, cfg)
}

fn module_targets_from(roots: &[Utf8PathBuf], declarations: &Declarations) -> Result<HashSet<Utf8PathBuf>> {
    if !declarations.skipped.is_empty() {
        let skipped = declarations
            .skipped
            .iter()
            .map(|(path, reason)| format!("{}: {reason}", encode_controls(path.as_str())))
            .collect::<Vec<_>>()
            .join(", ");

        return Err(error!(
            "cannot prove that a standalone Rust diff path is unowned because declaration analysis was incomplete ({skipped})"
        )
        .usage());
    }

    let declared = modules::resolved_declarations_with(&declarations.declared, modules::identity);
    let roots = roots.iter().map(|root| modules::identity(root)).collect::<Vec<_>>();
    let excluded = modules::excluded_resolved_files(&roots, &declared);
    let mut targets = HashSet::default();
    for (source, edges) in declared.iter() {
        for edge in edges {
            let Some(target) = &edge.target else {
                if edge.excluded
                    && matches!(
                        edge.kind,
                        modules::DeclarationKind::Module | modules::DeclarationKind::ShadowedModule
                    )
                {
                    continue;
                }
                return Err(error!(
                    "cannot prove that a standalone Rust diff path is unowned: `{}` contains an unresolved source inclusion",
                    encode_controls(source.as_str())
                )
                .usage());
            };
            if !declared.contains(target) && !excluded.contains(target) {
                return Err(error!(
                    "cannot prove that a standalone Rust diff path is unowned: `{}` declares module file `{}`, \
                     which is outside the declaration inventory",
                    encode_controls(source.as_str()),
                    encode_controls(target.as_str())
                )
                .usage());
            }
            let _inserted = targets.insert(target.clone());
        }
    }
    Ok(targets)
}

/// Loads cargo metadata for the tree at `dir`.
///
/// The feature selection has to match the one the build will use. Metadata decides which targets
/// exist and which files are walked, so discovering under one feature set and compiling under
/// another would place guards in files the compiler never sees.
///
/// Metadata and cfg/host queries are trusted, unbounded discovery setup. They do not use campaign
/// process-tree ownership, build deadlines, or cooperative cancellation.
pub fn load_metadata(dir: &Utf8Path, features: &FeatureArgs) -> Result<Metadata> {
    load_metadata_using(dir, features, execute_metadata)
}

/// Replaces Cargo metadata execution while retaining command construction and result handling.
#[cfg(test)]
type MetadataReader = Box<dyn FnMut(&MetadataCommand) -> std::result::Result<Metadata, cargo_metadata::Error>>;

#[cfg(test)]
thread_local! {
    static METADATA_READER: std::cell::RefCell<Option<MetadataReader>> = const { std::cell::RefCell::new(None) };
}

/// Installs a non-nestable current-thread reader and clears it even when the operation unwinds.
#[cfg(test)]
pub(crate) fn with_metadata_reader<T>(reader: MetadataReader, operation: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            METADATA_READER.with_borrow_mut(|slot| *slot = None);
        }
    }
    METADATA_READER.with_borrow_mut(|slot| {
        assert!(slot.is_none(), "a thread cannot install two Cargo metadata readers");
        *slot = Some(reader);
    });
    let _reset = Reset;
    operation()
}

fn execute_metadata(command: &MetadataCommand) -> std::result::Result<Metadata, cargo_metadata::Error> {
    #[cfg(test)]
    if let Some(result) = METADATA_READER.with_borrow_mut(|slot| slot.as_mut().map(|read| read(command))) {
        return result;
    }
    command.exec()
}

fn load_metadata_using(
    dir: &Utf8Path,
    features: &FeatureArgs,
    read: impl FnOnce(&MetadataCommand) -> std::result::Result<Metadata, cargo_metadata::Error>,
) -> Result<Metadata> {
    let mut command = MetadataCommand::new();

    let _builder = command.current_dir(dir).no_deps();

    apply_metadata_features(&mut command, features);

    read(&command).map_err(|cause| error!("could not read cargo metadata for `{dir}`").caused_by(cause))
}

fn load_survey_metadata_using(
    dir: &Utf8Path,
    features: &FeatureArgs,
    cache_inputs: bool,
    read: impl FnOnce(&MetadataCommand) -> std::result::Result<Metadata, cargo_metadata::Error>,
) -> Result<Metadata> {
    let mut command = MetadataCommand::new();
    let _builder = command.current_dir(dir);
    if !cache_inputs {
        let _builder = command.other_options(vec!["--offline".to_owned()]);
    }

    apply_metadata_features(&mut command, features);

    read(&command).map_err(|cause| {
        error!(
            "could not resolve resource dependencies for `{dir}` using {}Cargo metadata; \
             run `cargo metadata` and `cargo fetch` in that workspace, then retry",
            if cache_inputs { "" } else { "offline " }
        )
        .caused_by(cause)
    })
}

/// The local filesystem inputs Cargo's dependency graph exposes.
#[derive(Default)]
struct ExternalPathInputs {
    roots: Vec<Utf8PathBuf>,
    has_build_scripts: bool,
    resource_dependencies: Vec<super::resource_dependencies::Dependency>,
}

#[derive(Debug, PartialEq, Eq)]
enum MetadataFeatureOption {
    All,
    NoDefault,
    Some(Vec<String>),
}

fn metadata_feature_options(features: &FeatureArgs) -> Vec<MetadataFeatureOption> {
    let mut options = Vec::new();

    if features.all_features {
        options.push(MetadataFeatureOption::All);
    }

    if features.no_default_features {
        options.push(MetadataFeatureOption::NoDefault);
    }

    if !features.features.is_empty() {
        // Cargo accepts a comma-separated list in one argument and repetition across several, so
        // the entries are split apart here and handed over as the flat list they denote.
        let named = features
            .features
            .iter()
            .flat_map(|entry| {
                entry.split(
                    // #[gamma::skip(collection.reverse_array, reason = "The character array is a pattern membership set; reversing its order leaves every match unchanged.", tag = "equivalent")]
                    [',', ' '],
                )
            })
            .filter(|entry| !entry.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        options.push(MetadataFeatureOption::Some(named));
    }

    options
}

fn apply_metadata_features(command: &mut MetadataCommand, features: &FeatureArgs) {
    for option in metadata_feature_options(features) {
        let cargo = match option {
            MetadataFeatureOption::All => CargoOpt::AllFeatures,
            MetadataFeatureOption::NoDefault => CargoOpt::NoDefaultFeatures,
            MetadataFeatureOption::Some(named) => CargoOpt::SomeFeatures(named),
        };

        let _builder = command.features(cargo);
    }
}

/// Finds local packages Cargo resolves outside the workspace root.
///
/// Discovery reuses its complete dependency graph: a path dependency's
/// source is a filesystem input even though it is not a workspace target and can change without a
/// workspace file moving. Registry and git packages are identified by their locked source and are
/// covered by the lockfile; only local packages have no source identifier to carry that change.
/// Build scripts are different: any package's script can read arbitrary paths that metadata does
/// not enumerate, so their presence makes a snapshot incomplete.
#[cfg(test)]
fn external_path_inputs(dir: &Utf8Path, features: &FeatureArgs, root: &Utf8Path) -> Result<ExternalPathInputs> {
    let mut command = MetadataCommand::new();
    let _builder = command.current_dir(dir);
    apply_metadata_features(&mut command, features);

    let metadata = command
        .exec()
        .map_err(|cause| error!("could not read the external Cargo inputs for `{dir}`").caused_by(cause))?;
    external_path_inputs_from_metadata(&metadata, root)
}

fn external_path_inputs_from_metadata(metadata: &Metadata, root: &Utf8Path) -> Result<ExternalPathInputs> {
    let resource_dependencies = super::resource_dependencies::of(metadata);
    let workspace = crate::paths::physical(root)?;
    let mut roots = Vec::new();
    let mut has_build_scripts = false;

    for package in &metadata.packages {
        has_build_scripts |= package.targets.iter().any(|target| target.kind.contains(&TargetKind::CustomBuild));

        if package.source.is_some() {
            continue;
        }

        let directory = package
            .manifest_path
            .parent()
            .expect("Cargo manifest paths are absolute file paths");
        let directory = crate::paths::physical(directory)?;

        if !directory.starts_with(&workspace) {
            roots.push(directory);
        }
    }

    roots.sort();
    roots.dedup();

    Ok(ExternalPathInputs {
        roots,
        has_build_scripts,
        resource_dependencies,
    })
}

/// Names the packages a run mutates, following cargo's own selection rules.
///
/// Cargo acts on the package that owns the directory it was invoked from, and on the whole
/// workspace only when asked. Mutating every member by default would be a much worse surprise than
/// it is for `cargo build`: a run over an unasked-for member costs a full build and test suite per
/// mutant, in code the caller may not own, and a failure anywhere ends the run.
///
/// At the workspace root there is no owning package, so the default members decide, exactly as they
/// do for a bare `cargo test`. `workspace_default_members` needs cargo 1.71, and dereferencing it on
/// anything older panics, so an unavailable list falls back to the owning package, or to every
/// member — which is what cargo itself does for a virtual manifest that declares no `default-members`.
#[cfg_attr(coverage_nightly, coverage(off))]
fn selected_packages(metadata: &Metadata, args: &SelectArgs) -> HashSet<String> {
    selected_packages_with(metadata, args, |path| {
        path.canonicalize_utf8().unwrap_or_else(|_unresolved| path.to_owned())
    })
}

fn selected_packages_with(metadata: &Metadata, args: &SelectArgs, resolve: impl Fn(&Utf8Path) -> Utf8PathBuf) -> HashSet<String> {
    let members = || {
        metadata
            .workspace_packages()
            .iter()
            .map(|package| package.name.to_string())
            .collect()
    };
    let defaults = || -> Option<HashSet<String>> {
        metadata.workspace_default_members.is_available().then(|| {
            metadata
                .workspace_default_packages()
                .iter()
                .map(|package| package.name.to_string())
                .collect()
        })
    };

    if !args.packages.is_empty() {
        return args.packages.iter().cloned().collect();
    }

    if args.workspace {
        return members();
    }

    // At the workspace root cargo's own default members are the answer, and that is the one place
    // `owning_package` disagrees: a root which is *itself* a package and also declares
    // `default-members` resolves to the root package alone, so gamma mutates one crate while a bare
    // `cargo test` in the same directory runs another. The oracle is capped by this same selection,
    // so the divergence changes verdicts rather than only cost.
    if resolve(&args.dir) == resolve(&metadata.workspace_root)
        && let Some(selected) = defaults()
    {
        return selected;
    }

    if let Some(owner) = owning_package_with(metadata, &args.dir, &resolve) {
        return once(owner).collect();
    }

    defaults().unwrap_or_else(members)
}

/// Returns the workspace member whose directory contains `dir`, if any.
///
/// The deepest match wins, since a package may be nested inside another package's directory and the
/// inner one is the one cargo would act on. A directory that resolves to no member — the root of a
/// virtual manifest, or a directory outside the workspace entirely — has no owner.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
fn owning_package(metadata: &Metadata, dir: &Utf8Path) -> Option<String> {
    owning_package_with(metadata, dir, |path| {
        path.canonicalize_utf8().unwrap_or_else(|_unresolved| path.to_owned())
    })
}

fn owning_package_with(metadata: &Metadata, dir: &Utf8Path, resolve: impl Fn(&Utf8Path) -> Utf8PathBuf) -> Option<String> {
    let absolute = resolve(dir);
    let mut best: Option<(usize, String)> = None;

    for package in metadata.workspace_packages() {
        let home = package
            .manifest_path
            .parent()
            .expect("Cargo manifest paths are absolute file paths");

        let home = resolve(home);

        if !absolute.starts_with(&home) {
            continue;
        }

        let depth = home.components().count();

        if best.as_ref().is_none_or(|(deepest, _name)|
        // #[gamma::skip(relational.gt_to_ge, reason = "Cargo workspace packages have unique canonical manifest directories (one Cargo.toml per directory). For a fixed invocation directory, distinct ancestor directories form a strict component-depth chain, so two candidate packages cannot tie deepest depth. The change > to>= affects only the impossible tied-directory case.", tag = "equivalent")]
        depth > *deepest)
        {
            best = Some((depth, package.name.to_string()));
        }
    }

    best.map(|(_depth, name)| name)
}

/// Returns the first `--package` name that no workspace member answers to.
///
/// A misspelled package name would otherwise select nothing and report a clean run over an empty
/// population, which reads exactly like a workspace with no gaps in its tests.
fn unknown_packages<'args>(metadata: &Metadata, args: &'args SelectArgs) -> Option<&'args str> {
    let known: HashSet<&str> = metadata.workspace_packages().iter().map(|package| package.name.as_str()).collect();

    args.packages.iter().map(String::as_str).find(|wanted| !known.contains(wanted))
}

/// Returns whether a target contains code worth mutating.
///
/// Test, bench and example targets are excluded: mutating a test measures the tests' tests, and
/// mutating an example measures nothing at all, since examples are usually not run by the suite.
///
/// Proc-macro targets are excluded for a sharper reason: no mutant of one can ever be killed. A
/// proc macro runs inside `rustc`, while some *other* crate is being compiled, but a run builds the
/// tree once and only then selects one mutant per test process. By the time a test is watching, the
/// macro has long since finished its work, so every mutant of it survives however good the suite
/// is. Including them would charge a project the full cost of building and testing each one and
/// then hand back a pile of survivors that say nothing about its tests — which is exactly the kind
/// of unearned noise that teaches people to stop reading the score.
///
/// The way to get a proc macro under mutation is to keep its logic in an ordinary library that the
/// macro crate delegates to, which is what this project does with `cargo-gamma-attrs-impl`.
///
/// The guard runtime is excluded for a third reason, and it is the plainest of the three: a mutant
/// is only ever reached through a call to the runtime that decides whether it is active, so
/// mutating the runtime would place that call inside the very crate that defines it. The result
/// does not compile, and no amount of test quality changes that. This only bites a workspace that
/// vendors or develops the runtime itself — which is to say, this one — but the exclusion belongs
/// here rather than in a local ignore file, because it follows from how mutants are switched on
/// rather than from anything particular to this repository.
///
/// A binary whose `required-features` are not all enabled is excluded too, because cargo will not
/// build it. Surveying it costs the run a target's worth of mutants that cannot compile, reported
/// as unviable and retried through the rollback loop, all of it about a target the build never had.
/// `enabled` is what the feature closure worked out for the target's own package, and `None` — a
/// package the closure never described — keeps the target, since proving a gate unmet is what
/// having no answer makes impossible.
///
/// This decides targets rather than files, and the walk that follows a surviving target takes its
/// whole source directory: a gated `[[bin]]` whose file sits beside `lib.rs` is still reached
/// through the library. That is the same over-inclusion the walk carries throughout, and the safe
/// direction to err in.
fn is_mutable_target(target: &Target, enabled: Option<&Vec<String>>) -> bool {
    if target.name == crate::exec::RUNTIME_CRATE {
        return false;
    }

    // #[gamma::skip(iter.any_to_all, reason = "Cargo metadata gives a target one primary kind; any and all are therefore identical for the accepted-kind predicate")]
    let kind = target
        .kind
        .iter()
        .any(|kind| matches!(kind.to_string().as_str(), "lib" | "rlib" | "cdylib" | "bin"));

    // Library targets carry no `required-features` — cargo rejects a manifest that gives them
    // any — so this is the binary gate and nothing else.
    kind && enabled.is_none_or(|on| {
        target.required_features.iter().all(|required| {
            // A `dependency/feature` requirement is about another package's feature table, which
            // this closure does not key by, so it is left as satisfied rather than guessed at.
            required.contains('/') || on.iter().any(|feature| feature == required)
        })
    })
}

/// Names every test target the workspace declares.
///
/// The name is what cargo reports as `target.name` for the binary it builds, and so is what a
/// `--include-test` or `--exclude-test` pattern is written against. Bench and example targets are
/// listed when they carry `test = true`, because cargo builds and runs those as test binaries too,
/// and a run that cannot name them cannot take them out of the oracle.
///
/// Names are deduplicated because two workspace members may each have a `tests/integration.rs`,
/// and a pattern naming it means both. That is the honest reading: these patterns select targets,
/// and `--test-package` is what selects by package.
fn test_targets(metadata: &Metadata) -> Vec<String> {
    let mut names: Vec<String> = metadata
        .workspace_packages()
        .iter()
        .flat_map(|package| package.targets.iter())
        .filter(|target| target.test)
        .map(|target| target.name.clone())
        .collect();

    names.sort();
    names.dedup();
    names
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibraryTestTarget {
    pub(crate) package: String,
    pub(crate) target: String,
}

fn library_tests(metadata: &Metadata) -> Vec<LibraryTestTarget> {
    let mut tests: Vec<LibraryTestTarget> = metadata
        .workspace_packages()
        .iter()
        .flat_map(|package| {
            package
                .targets
                .iter()
                .filter(|target| target.test && target_is_library(target))
                .map(|target| LibraryTestTarget {
                    package: package.name.to_string(),
                    target: target.name.clone(),
                })
        })
        .collect();

    tests.sort_by(|left, right| (&left.package, &left.target).cmp(&(&right.package, &right.target)));
    tests.dedup();
    tests
}

fn target_is_library(target: &Target) -> bool {
    target.kind.iter().any(|kind| {
        matches!(
            kind,
            TargetKind::Lib | TargetKind::RLib | TargetKind::DyLib | TargetKind::CDyLib | TargetKind::StaticLib | TargetKind::ProcMacro
        )
    })
}

/// Returns whether a file passes the include and exclude patterns.
#[cfg(test)]
fn is_included(path: &Utf8Path, args: &SelectArgs) -> bool {
    FilePatterns::new(args).includes(path)
}

/// Lists every `.rs` file under a directory, in a deterministic order.
///
/// Every failure is reported rather than skipped, which is the opposite of what a walk usually
/// does. This is the sole producer of the candidate file list for the whole population, and a walk
/// error is per *entry*: an unreadable subdirectory yields one error and then simply produces no
/// descendants, so a swallow deletes that entire subtree from the population. Nothing downstream
/// can notice — inclusion filtering, target mutability and the score denominator are all computed
/// over whatever survives — and the run reports a *higher* score with no warning and no non-zero
/// exit, which is the one direction this tool must never fail in.
///
/// A path that is not UTF-8 is refused only when it names a Rust source file. Such a file would
/// have been mutated and now cannot even be named, while a file of any other kind was never part
/// of the population and its spelling is nobody's business here.
fn walk_rust_files(directory: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    walk_rust_files_excluding(directory, &[])
}

// #[gamma::skip(iter.remove_sort, reason = "filesystem traversal order is platform-dependent; callers consume this as a set and deterministic ordering is retained solely for stable diagnostics")]
fn walk_rust_files_excluding(directory: &Utf8Path, excluded: &[Utf8PathBuf]) -> Result<Vec<Utf8PathBuf>> {
    let mut found: Vec<Utf8PathBuf> = Vec::new();

    let entries = WalkDir::new(directory)
        .into_iter()
        .filter_entry(|entry| !entry.file_type().is_dir() || !excluded.iter().any(|path| entry.path() == path.as_std_path()));
    for entry in entries {
        let entry = entry.map_err(|cause| error!("could not list the source files under `{directory}`").caused_by(cause))?;

        // #[gamma::skip(all, reason = "a directory has no rs extension and the following match discards it as a non-source path anyway")]
        if entry.file_type().is_dir() {
            continue;
        }

        let rust = entry.path().extension() == Some(OsStr::new("rs"));

        match Utf8PathBuf::from_path_buf(entry.into_path()) {
            Ok(path) if rust => found.push(path),
            Ok(_other) => {}
            Err(path) if rust => {
                return Err(error!(
                    "the source file `{}` under `{directory}` has a path that is not UTF-8, so it cannot be mutated",
                    path.display()
                ));
            }
            Err(_other) => {}
        }
    }

    found.sort();

    Ok(found)
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[test]
    fn opaque_macro_items_do_not_invent_item_attributes() {
        let item: syn::Item = syn::parse_str("macro opaque() {}").unwrap();
        assert_eq!(super::item_attributes(&item), &[]);
    }

    use core::error::Error as _;
    use std::ffi::OsString;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt as _;

    use serde_json::{from_str, from_value, json};
    use syn::{Item, parse_file, parse_str};
    use tempfile::TempDir;

    use super::*;
    use crate::testing::discover_fixture::counting_mutant;

    #[test]
    fn direct_surveys_validate_the_supplied_shard_before_reading_metadata() {
        for (count, index, weights, expected) in [
            (0, 0, vec![], "at least 1"),
            (2, 2, vec![], "out of range"),
            (3, 1, vec![3, 1], "number of shard weights"),
            (2, 1, vec![0, 1], "positive"),
            (2, 1, vec![u32::MAX, 1], "exceeds"),
        ] {
            let args = SelectArgs {
                shard_weights: weights,
                name_patterns: vec!["[".into()],
                ..SelectArgs::default()
            };
            let error = Survey::for_build(&args, Some((count, index)), &CargoOptions::default()).unwrap_err();
            assert!(error.is_usage() && error.to_string().contains(expected), "{error}");
            let error = Survey::for_build(&args, None, &CargoOptions::default()).unwrap_err();
            assert!(error.to_string().contains("invalid --re"), "{error}");
        }
    }

    fn selection_metadata() -> Metadata {
        let mut metadata: Metadata = from_str(include_str!("../../tests/fixtures/correctness/resource-dependencies.json")).unwrap();
        let mut unrelated = metadata.packages[1].clone();
        unrelated.name = from_str("\"gamma\"").unwrap();
        unrelated.id.repr = "path+file:///fixture/gamma#1.2.3".into();
        unrelated.manifest_path = "C:/outside/gamma/Cargo.toml".into();
        unrelated.targets[0].src_path = "C:/fixture/gamma/src/lib.rs".into();
        metadata.workspace_members.push(unrelated.id.clone());
        metadata.packages.push(unrelated);
        metadata
    }

    fn inventory_survey(
        metadata: &Metadata,
        args: &SelectArgs,
        walk: impl FnMut(&Utf8Path, &[Utf8PathBuf]) -> Result<Vec<Utf8PathBuf>>,
        read_diff: impl FnOnce(&Utf8Path) -> Result<Diff>,
    ) -> Result<Survey> {
        Survey::for_build_with_metadata(
            args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            metadata,
            ExternalPathInputs::default(),
            false,
            |_, _| Ok(()),
            |_, _, _| Cfgs::unconditional(),
            walk,
            |_, _, _| Ok(()),
            read_diff,
        )
    }

    #[test]
    fn discovery_returns_profile_collisions_before_selecting_sources() {
        let metadata = selection_metadata();
        let failure = Survey::for_build_with_metadata(
            &SelectArgs::default(),
            None,
            None,
            &CargoOptions::default().with_default_profile(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            false,
            |cargo, root| {
                assert_eq!(cargo.effective_profile(), Some("gamma-default"));
                assert_eq!(root, metadata.workspace_root);
                Err(error!("scripted profile collision").usage())
            },
            |_, _, _| panic!("profile collisions must precede configuration discovery"),
            |_, _| panic!("profile collisions must precede source walking"),
            |_, _, _| panic!("profile collisions must precede exclusion validation"),
            |_| panic!("profile collisions must precede diff reading"),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "scripted profile collision");
    }

    #[test]
    fn a_package_script_can_be_excluded_without_becoming_a_mutation_target() {
        let root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/standalone-diff");
        let mut metadata = selection_metadata();
        metadata.workspace_root = root.clone();
        metadata.workspace_members.truncate(1);
        metadata.packages.truncate(1);
        metadata.packages[0].manifest_path = root.join("Cargo.toml");
        metadata.packages[0].targets.truncate(1);
        metadata.packages[0].targets[0].src_path = root.join("unowned/lib.rs");
        let mut args = SelectArgs {
            dir: root,
            workspace: true,
            in_diff: Some("script.patch".into()),
            ..SelectArgs::default()
        };
        let survey = |args: &SelectArgs, path: &str| {
            inventory_survey(&metadata, args, walk_rust_files_excluding, |_| {
                Ok(Diff::parse(&format!("--- a/{path}\n+++ b/{path}\n@@ -0,0 +1 @@\n+changed\n")))
            })
        };
        assert!(survey(&args, "script.rs").unwrap_err().is_usage());
        args.exclude_files.push("script*.rs".into());
        assert!(survey(&args, "script.rs").unwrap().files.is_empty());
        assert_eq!(survey(&args, "unowned/lib.rs").unwrap().files.len(), 1);
        assert!(survey(&args, "script-missing.rs").unwrap_err().is_usage());
    }

    #[test]
    fn a_survey_skips_an_external_script_only_when_it_is_unowned() {
        let root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/standalone-diff");
        let mut metadata = selection_metadata();
        metadata.workspace_root = root.clone();
        metadata.workspace_members.truncate(1);
        metadata.packages.truncate(1);
        let args = SelectArgs {
            dir: root.clone(),
            workspace: true,
            in_diff: Some("script.patch".into()),
            ..SelectArgs::default()
        };
        let mut survey = |package: &str| {
            metadata.packages[0].manifest_path = root.join(package).join("Cargo.toml");
            metadata.packages[0].targets.truncate(1);
            metadata.packages[0].targets[0].src_path = root.join(package).join("lib.rs");
            inventory_survey(&metadata, &args, walk_rust_files_excluding, |_| {
                Ok(Diff::parse("--- script.rs\n+++ script.rs\n@@ -0,0 +1 @@\n+pub fn work() {}\n"))
            })
        };

        assert!(survey("unowned").unwrap().files.is_empty());
        let failure = survey("owned").unwrap_err();
        assert!(failure.is_usage(), "{failure}");
        let owner = root.join("owned").join("lib.rs").canonicalize_utf8().unwrap();
        let script = root.join("script.rs").canonicalize_utf8().unwrap();
        assert_eq!(
            failure.message(),
            format!(
                "cannot prove that a standalone Rust diff path is unowned: `{owner}` declares module file `{script}`, \
                 which is outside the declaration inventory"
            )
        );
    }

    #[test]
    fn oct29_nonmutable_inventory_requires_a_diff_and_a_validation_scope() {
        // Patterns or trait exclusions request workspace-wide validation. Beta remains unselected,
        // so recognizing its test diff must not add that source to the mutation population.
        for (in_diff, patterns, exclusions, recognize_test) in [
            (false, false, false, false),
            (true, false, false, false),
            (true, true, false, true),
            (true, false, true, true),
        ] {
            let mut metadata = selection_metadata();
            for package in &mut metadata.packages[..2] {
                let mut target = package.targets[0].clone();
                target.kind = vec![TargetKind::Test];
                target.src_path = package.manifest_path.parent().unwrap().join("tests/regression.rs");
                package.targets.push(target);
            }
            let args = SelectArgs {
                dir: metadata.workspace_root.clone(),
                packages: vec!["alpha".into()],
                in_diff: in_diff.then(|| "inventory-diff".into()),
                files: if patterns { vec!["alpha/**/*.rs".into()] } else { Vec::new() },
                exclude_trait_impls: if exclusions { vec!["Debug".into()] } else { Vec::new() },
                ..SelectArgs::default()
            };
            let mut beta_walks = 0;
            let surveyed = inventory_survey(
                &metadata,
                &args,
                |directory, _| {
                    if directory.file_name() == Some("tests") {
                        assert!(in_diff, "without a diff, test inventory must not introduce walk failures");
                        if directory == Utf8Path::new("C:/fixture/beta/tests") {
                            assert!(recognize_test, "resource evidence alone must not inventory unselected tests");
                            beta_walks += 1;
                        }
                        Ok(vec![directory.join("regression.rs")])
                    } else {
                        Ok(vec![directory.join("lib.rs")])
                    }
                },
                |_| {
                    Ok(Diff::parse(if recognize_test {
                        "--- a/beta/tests/regression.rs\n+++ b/beta/tests/regression.rs\n@@ -0,0 +1 @@\n+changed\n"
                    } else {
                        "--- a/alpha/src/lib.rs\n+++ b/alpha/src/lib.rs\n@@ -0,0 +1 @@\n+changed\n"
                    }))
                },
            )
            .unwrap();
            assert_eq!(beta_walks, usize::from(recognize_test));
            if recognize_test {
                assert!(surveyed.diff.unwrap().touches_file(Utf8Path::new("beta/tests/regression.rs")));
                assert!(surveyed.files.is_empty(), "recognizing tests must not select them for mutation");
            } else {
                assert_eq!(
                    surveyed.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(),
                    ["alpha/src/lib.rs"]
                );
            }
        }
    }

    #[test]
    fn oct29_nonmutable_inventory_reports_source_walk_and_helper_failures() {
        for stage in ["source", "walk", "helper"] {
            let mut metadata = selection_metadata();
            let mut target = metadata.packages[0].targets[0].clone();
            target.kind = vec![TargetKind::Test];
            target.src_path = if stage == "source" {
                "C:/outside/regression.rs".into()
            } else {
                "C:/fixture/alpha/tests/regression.rs".into()
            };
            metadata.packages[0].targets.push(target);
            let args = SelectArgs {
                dir: metadata.workspace_root.clone(),
                packages: vec!["alpha".into()],
                in_diff: Some("inventory-diff".into()),
                ..SelectArgs::default()
            };
            let failure = inventory_survey(
                &metadata,
                &args,
                |directory, _| {
                    if directory.file_name() == Some("tests") {
                        if stage == "walk" {
                            Err(error!("inventory walk denied"))
                        } else {
                            Ok(vec!["C:/outside/helper.rs".into()])
                        }
                    } else {
                        Ok(vec![directory.join("lib.rs")])
                    }
                },
                |_| Ok(Diff::parse("")),
            )
            .unwrap_err();
            if stage == "walk" {
                assert_eq!(failure.message(), "inventory walk denied");
            } else {
                let path = if stage == "source" { "regression.rs" } else { "helper.rs" };
                assert_eq!(
                    failure.message(),
                    format!(
                        "package `alpha` has the source file `C:/outside/{path}`, which lies outside the workspace root `C:/fixture`; \
                         gamma cannot mutate a file it cannot place inside its scratch copy"
                    )
                );
            }
        }
    }

    #[test]
    fn oct29_metadata_name_patterns_filter_the_scanned_population() {
        // Metadata and walking are scripted; scanning intentionally reads this immutable Rust fixture.
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let source = root.join("tests/fixtures/completed-recovery/lib.rs");
        let mut metadata = selection_metadata();
        metadata.workspace_root = root.clone();
        metadata.packages[0].manifest_path = root.join("Cargo.toml");
        metadata.packages[0].targets.truncate(1);
        metadata.packages[0].targets[0].src_path = source.clone();
        let args = SelectArgs {
            dir: root,
            packages: vec!["alpha".into()],
            ..SelectArgs::default()
        };
        let mut survey = Survey::for_build_with_metadata(
            &args,
            Some(RegexSet::new([r"\[relational\.lt_to_le\]"]).unwrap()),
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            true,
            |_, _| Ok(()),
            |_, _, _| Cfgs::unconditional(),
            |_, _| Ok(vec![source.clone()]),
            |_, _, _| Ok(()),
            |_| unreachable!("no diff was requested"),
        )
        .unwrap();
        let selection = Selection::parse("all").unwrap();
        let filtered = survey.scan(None, &selection, &mut 0).unwrap();
        assert!(!filtered.mutants.is_empty());
        assert!(
            filtered
                .mutants
                .iter()
                .all(|mutant| mutant.mutator.as_ref() == "relational.lt_to_le"),
            "{:?}",
            filtered.mutants
        );
        survey.name_patterns = None;
        let unfiltered = survey.scan(None, &selection, &mut 0).unwrap();
        assert!(unfiltered.mutants.len() > filtered.mutants.len());
        assert!(
            unfiltered
                .mutants
                .iter()
                .any(|mutant| mutant.mutator.as_ref() != "relational.lt_to_le")
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "One fixture checks mutation, test, example, and build-script inventories against the same diff."
    )]
    fn diff_recognizes_nonmutated_targets_and_their_helpers_without_mutating_them() {
        let mut metadata = selection_metadata();
        let package = &mut metadata.packages[0];
        for (kind, path) in [
            (TargetKind::Test, "tests/regression.rs"),
            (TargetKind::Test, "tests/second.rs"),
            (TargetKind::Example, "examples/demo.rs"),
            (TargetKind::Test, "regression.rs"),
            (TargetKind::Example, "demo.rs"),
            (TargetKind::CustomBuild, "build.rs"),
        ] {
            let mut target = package.targets[0].clone();
            target.kind = vec![kind];
            target.name = path.to_owned();
            target.src_path = Utf8Path::new("C:/fixture/alpha").join(path);
            package.targets.push(target);
        }
        metadata.target_directory = "C:/fixture/alpha/build-output".into();
        let args = SelectArgs {
            dir: metadata.workspace_root.clone(),
            packages: vec!["alpha".into()],
            in_diff: Some("scripted-diff".into()),
            ..SelectArgs::default()
        };
        let mut directories = Vec::new();
        let survey = Survey::for_build_with_metadata(
            &args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            true,
            |_, _| Ok(()),
            |_, _, _| Cfgs::unconditional(),
            |directory, excluded| {
                directories.push(directory.to_owned());
                if directory.file_name() == Some("src") {
                    assert!(excluded.is_empty(), "ordinary mutation discovery must remain unpruned");
                } else {
                    for path in [
                        "C:/fixture/alpha/build-output",
                        "C:/fixture/target",
                        "C:/fixture/.git",
                        "C:/fixture/alpha/target",
                        "C:/fixture/alpha/.git",
                    ] {
                        assert!(excluded.contains(&Utf8PathBuf::from(path)), "{path}");
                    }
                }
                match directory.file_name() {
                    Some("src") => Ok(["lib.rs", "extra.rs", "lib.rs"].map(|path| directory.join(path)).to_vec()),
                    Some("tests") => Ok(vec![directory.join("regression.rs"), directory.join("common/mod.rs")]),
                    Some("examples") => Ok(vec![directory.join("demo.rs")]),
                    Some("alpha") => Ok(["regression.rs", "demo.rs", "support/helper.rs"].map(|path| directory.join(path)).to_vec()),
                    other => panic!("unexpected source inventory: {other:?}"),
                }
            },
            |_, _, _| Ok(()),
            |path| {
                assert_eq!(path, Utf8Path::new("scripted-diff"));
                Ok(Diff::parse(concat!(
                    "--- /other/checkout/alpha/src/lib.rs\n+++ /other/checkout/alpha/src/lib.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- /other/checkout/alpha/tests/regression.rs\n+++ /other/checkout/alpha/tests/regression.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- a/alpha/tests/common/mod.rs\n+++ b/alpha/tests/common/mod.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- /other/checkout/alpha/examples/demo.rs\n+++ /other/checkout/alpha/examples/demo.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- a/alpha/regression.rs\n+++ b/alpha/regression.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- a/alpha/demo.rs\n+++ b/alpha/demo.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- a/alpha/support/helper.rs\n+++ b/alpha/support/helper.rs\n@@ -0,0 +1 @@\n+changed\n",
                    "--- a/alpha/build.rs\n+++ b/alpha/build.rs\n@@ -0,0 +1 @@\n+changed\n",
                )))
            },
        )
        .unwrap();
        assert_eq!(
            directories
                .iter()
                .map(|directory| directory.strip_prefix("C:/fixture/alpha").unwrap())
                .collect::<Vec<_>>(),
            ["src", "tests", "examples", ""].map(Utf8Path::new)
        );
        assert_eq!(
            survey.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(),
            ["alpha/src/lib.rs"]
        );
        assert_eq!(survey.by_package["alpha"], [0]);
        assert_eq!(
            survey.declaration_files["alpha"],
            ["extra.rs", "lib.rs"].map(|path| Utf8Path::new("C:/fixture/alpha/src").join(path))
        );
        let diff = survey.diff.unwrap();
        for path in [
            "alpha/src/lib.rs",
            "alpha/tests/regression.rs",
            "alpha/tests/common/mod.rs",
            "alpha/examples/demo.rs",
            "alpha/regression.rs",
            "alpha/demo.rs",
            "alpha/support/helper.rs",
            "alpha/build.rs",
        ] {
            assert!(diff.touches_file(Utf8Path::new(path)), "{path}");
        }
    }

    #[test]
    fn validation_walk_prunes_excluded_subtrees_without_losing_helper_sources() {
        let root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/isolation-graph");
        let listed = walk_rust_files_excluding(&root, &[root.join("ordinary"), root.join("application/src/lib.rs")]).unwrap();
        assert_eq!(
            listed,
            [
                "application/src/lib.rs",
                "application/tests/integration.rs",
                "dependency/src/lib.rs"
            ]
            .map(|path| root.join(path))
        );
        assert_eq!(
            walk_rust_files(&root).unwrap(),
            [
                "application/src/lib.rs",
                "application/tests/integration.rs",
                "dependency/src/lib.rs",
                "ordinary/src/lib.rs",
                "ordinary/src/main.rs",
            ]
            .map(|path| root.join(path))
        );
    }

    #[test]
    fn oct25_metadata_selection_keeps_resource_roots_and_exact_sorted_populations() {
        let metadata = selection_metadata();
        let args = SelectArgs {
            dir: metadata.workspace_root.clone(),
            packages: vec!["alpha".into()],
            ..SelectArgs::default()
        };
        let mut directories = Vec::new();
        let survey = Survey::for_build_with_metadata(
            &args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            false,
            |_, _| Ok(()),
            |_, _, _| Cfgs::unconditional(),
            |directory, excluded| {
                assert_eq!(excluded.len(), 0);
                if directory == Utf8Path::new("C:/fixture/gamma/src") {
                    return Err(error!("the unselected package must not introduce a walk failure"));
                }
                directories.push(directory.to_owned());
                Ok(["z.rs", "a.rs", "z.rs", "last.rs"].map(|name| directory.join(name)).to_vec())
            },
            validate_trait_exclusions,
            Diff::read,
        )
        .unwrap();
        assert_eq!(directories, ["C:/fixture/alpha/src", "C:/fixture/beta/src"].map(Utf8PathBuf::from));
        assert_eq!(
            survey.files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(),
            ["alpha/src/a.rs", "alpha/src/last.rs", "alpha/src/z.rs"]
        );
        assert_eq!(survey.by_package["alpha"], [0, 1, 2]);
        assert_eq!(survey.selected, ["alpha"]);
        assert_eq!(survey.specs["gamma"].0, Utf8Path::new(""));
        assert_eq!(
            survey.declaration_files["alpha"],
            ["a.rs", "last.rs", "z.rs"].map(|name| Utf8Path::new("C:/fixture/alpha/src").join(name))
        );
        assert_eq!(
            survey.declaration_files["beta"],
            ["a.rs", "last.rs", "z.rs"].map(|name| Utf8Path::new("C:/fixture/beta/src").join(name))
        );
        assert_eq!(survey.declaration_files.len(), 2);
        assert_eq!(survey.source_dirs, [Utf8PathBuf::from("C:/fixture/alpha/src")]);
        assert_eq!(
            survey.roots["alpha"],
            ["C:/fixture/alpha/src/lib.rs", "C:/fixture/alpha/src/main.rs"].map(Utf8PathBuf::from)
        );
        assert_eq!(survey.roots["beta"], [Utf8PathBuf::from("C:/fixture/beta/src/lib.rs")]);
        assert_eq!(survey.roots.len(), 2);
        assert_eq!(survey.resource_dependencies, super::super::resource_dependencies::of(&metadata));
    }

    #[test]
    fn oct25_cached_resource_inventory_is_selected_without_recomputing_metadata() {
        let metadata = selection_metadata();
        let args = SelectArgs {
            dir: metadata.workspace_root.clone(),
            packages: vec!["alpha".into()],
            ..SelectArgs::default()
        };
        let expected = super::super::resource_dependencies::of(&metadata);
        for cache_inputs in [false, true] {
            let mut directories = Vec::new();
            let survey = Survey::for_build_with_metadata(
                &args,
                None,
                None,
                &CargoOptions::default(),
                &FeatureArgs::default(),
                &metadata,
                ExternalPathInputs::default(),
                cache_inputs,
                |_, _| Ok(()),
                |_, _, _| Cfgs::unconditional(),
                |directory, excluded| {
                    assert_eq!(excluded.len(), 0);
                    directories.push(directory.to_owned());
                    Ok(vec![directory.join("lib.rs")])
                },
                validate_trait_exclusions,
                Diff::read,
            )
            .unwrap();
            assert_eq!(
                survey.resource_dependencies,
                if cache_inputs { Vec::new() } else { expected.clone() }
            );
            assert_eq!(directories.len(), if cache_inputs { 1 } else { 2 });
            assert_eq!(survey.declaration_files.len(), if cache_inputs { 1 } else { 2 });
        }
    }

    #[test]
    fn oct25_pattern_validation_walks_unselected_packages_without_mutating_them() {
        let mut metadata = selection_metadata();
        let mut extra_target = metadata.packages[0].targets[1].clone();
        extra_target.src_path = "C:/fixture/beta/tools/main.rs".into();
        metadata.packages[1].targets.push(extra_target);
        let args = SelectArgs {
            dir: metadata.workspace_root.clone(),
            packages: vec!["alpha".into()],
            files: vec!["alpha/**/*.rs".into(), "gamma/**/*.rs".into()],
            ..SelectArgs::default()
        };
        let mut directories = Vec::new();
        let survey = Survey::for_build_with_metadata(
            &args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            false,
            |_, _| Ok(()),
            |_, _, _| Cfgs::unconditional(),
            |directory, excluded| {
                assert_eq!(excluded.len(), 0);
                directories.push(directory.to_owned());
                Ok(vec![directory.join("lib.rs")])
            },
            validate_trait_exclusions,
            Diff::read,
        )
        .unwrap();
        assert_eq!(
            directories,
            [
                "C:/fixture/alpha/src",
                "C:/fixture/beta/src",
                "C:/fixture/beta/tools",
                "C:/fixture/gamma/src",
            ]
            .map(Utf8PathBuf::from)
        );
        assert_eq!(survey.files.len(), 1);
        assert_eq!(survey.files[0].path, Utf8Path::new("alpha/src/lib.rs"));
        assert_eq!(survey.declaration_files.len(), 2);
        assert_eq!(survey.roots.len(), 2);
        assert_eq!(
            survey.source_dirs,
            [
                "C:/fixture/alpha/src",
                "C:/fixture/beta/src",
                "C:/fixture/beta/tools",
                "C:/fixture/gamma/src",
            ]
            .map(Utf8PathBuf::from)
        );
    }

    #[test]
    fn oct25_trait_exclusion_validation_walks_unselected_packages_without_mutating_them() {
        let metadata = selection_metadata();
        let args = SelectArgs {
            dir: metadata.workspace_root.clone(),
            packages: vec!["alpha".into()],
            exclude_trait_impls: vec!["Debug".into()],
            ..SelectArgs::default()
        };
        let mut directories = Vec::new();
        let checked = std::cell::Cell::new(false);
        let survey = Survey::for_build_with_metadata(
            &args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            false,
            |_, _| Ok(()),
            |_, _, _| Cfgs::unconditional(),
            |directory, excluded| {
                assert_eq!(excluded.len(), 0);
                directories.push(directory.to_owned());
                Ok(vec![directory.join("lib.rs")])
            },
            |excluded, files, _| {
                assert_eq!(excluded, ["Debug"]);
                assert_eq!(
                    files
                        .iter()
                        .map(|file| (file.package.as_str(), file.path.as_str()))
                        .collect::<Vec<_>>(),
                    [
                        ("alpha", "alpha/src/lib.rs"),
                        ("beta", "beta/src/lib.rs"),
                        ("gamma", "gamma/src/lib.rs"),
                    ]
                );
                checked.set(true);
                Ok(())
            },
            Diff::read,
        )
        .unwrap();
        assert!(checked.get());
        assert_eq!(
            directories,
            ["C:/fixture/alpha/src", "C:/fixture/beta/src", "C:/fixture/gamma/src"].map(Utf8PathBuf::from)
        );
        assert_eq!(survey.files.len(), 1);
        assert_eq!(survey.files[0].path, Utf8Path::new("alpha/src/lib.rs"));
        assert_eq!(
            survey.source_dirs,
            ["C:/fixture/alpha/src", "C:/fixture/beta/src", "C:/fixture/gamma/src"].map(Utf8PathBuf::from)
        );
    }

    #[test]
    fn oct25_diff_resolution_indexes_resource_only_packages_only_when_exclusions_require_them() {
        let metadata = selection_metadata();
        for checking_exclusions in [false, true] {
            let args = SelectArgs {
                dir: metadata.workspace_root.clone(),
                packages: vec!["alpha".into()],
                in_diff: Some("owned-diff".into()),
                exclude_trait_impls: if checking_exclusions { vec!["Debug".into()] } else { Vec::new() },
                ..SelectArgs::default()
            };
            let result = Survey::for_build_with_metadata(
                &args,
                None,
                None,
                &CargoOptions::default(),
                &FeatureArgs::default(),
                &metadata,
                ExternalPathInputs::default(),
                false,
                |_, _| Ok(()),
                |_, _, _| Cfgs::unconditional(),
                |directory, excluded| {
                    assert_eq!(excluded.len(), 0);
                    Ok(vec![directory.join("lib.rs")])
                },
                |_, _, _| Ok(()),
                |path| {
                    assert_eq!(path, Utf8Path::new("owned-diff"));
                    Ok(Diff::parse(
                        "--- a/beta/src/lib.rs\n+++ b/beta/src/lib.rs\n@@ -0,0 +1,1 @@\n+changed\n",
                    ))
                },
            );
            if checking_exclusions {
                let survey = result.unwrap();
                assert!(survey.files.is_empty());
                assert!(survey.by_package.is_empty());
                assert!(survey.diff.unwrap().touches_file(Utf8Path::new("beta/src/lib.rs")));
            } else {
                let failure = result.unwrap_err();
                assert_eq!(
                    failure.message(),
                    "the diff names 1 path of Rust source that this workspace does not contain (b/beta/src/lib.rs); \
                     continuing would silently generate no mutants for them and report a score for a \
                     population that never included them"
                );
            }
        }
    }

    #[test]
    fn oct25_metadata_selection_preserves_walk_failure_as_an_error() {
        let metadata = selection_metadata();
        let args = SelectArgs {
            dir: metadata.workspace_root.clone(),
            ..SelectArgs::default()
        };
        let failure = Survey::for_build_with_metadata(
            &args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            false,
            |_, _| Ok(()),
            |_, _, _| panic!("configuration must not run after a failed walk"),
            |directory, excluded| {
                assert_eq!(excluded.len(), 0);
                assert_eq!(directory, Utf8Path::new("C:/fixture/alpha/src"));
                Err(error!("scripted source inventory failure"))
            },
            |_, _, _| panic!("exclusion validation must not run after a failed walk"),
            Diff::read,
        )
        .unwrap_err();
        assert_eq!(failure.message(), "scripted source inventory failure");
    }

    #[test]
    fn discovery_spawn_failure_cancels_admitted_workers_before_the_fixed_barrier() {
        // These counters count completed events after scoped workers join, never publish results.
        let ran = AtomicUsize::new(0);
        let error = run_workers(
            NonZero::new(3).unwrap(),
            |_worker| {
                let _previous = ran.fetch_add(1, Ordering::Relaxed);
                panic!("an incomplete pool must not enter discovery's fixed barriers");
            },
            |worker| {
                if worker == 1 {
                    Err(std::io::Error::other("second spawn failed"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("second spawn failed"));
        assert_eq!(ran.load(Ordering::Relaxed), 0);
        assert_eq!(
            run_workers(NonZero::new(3).unwrap(), |worker| worker * 2, |_worker| Ok(())).unwrap(),
            [0, 2, 4]
        );
    }

    #[test]
    fn discovery_admission_stops_at_the_first_refusal_without_trying_another_worker() {
        let mut attempts = Vec::new();
        let failure = run_workers(
            NonZero::new(4).unwrap(),
            |worker| worker,
            |worker| {
                attempts.push(worker);
                if worker == 1 {
                    Err(std::io::Error::other("first refusal"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(attempts, [0, 1]);
        assert!(failure.to_string().contains("first refusal"));
    }

    #[test]
    fn an_admission_panic_releases_waiting_workers_without_running_an_incomplete_pool() {
        // Scoped workers finish even on unwind; this event count does not publish worker state.
        let ran = AtomicUsize::new(0);
        let failure = catch_unwind(AssertUnwindSafe(|| {
            run_workers(
                NonZero::new(2).unwrap(),
                |_| {
                    ran.fetch_add(1, Ordering::Relaxed);
                },
                |worker| {
                    assert_ne!(worker, 1, "injected admission panic");
                    Ok(())
                },
            )
        }));
        let _panic = failure.expect_err("the injected admission panic must propagate");
        assert_eq!(ran.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn selected_scans_and_declaration_batches_return_explicit_worker_refusals() {
        let root = Utf8Path::new("discovery-worker-refusal");
        let path = root.join("src/lib.rs");
        let target = TargetFile {
            path: "src/lib.rs".into(),
            absolute: path.clone(),
            package: "subject".into(),
            source: None,
        };
        let selection = Selection::parse("literal.int_to_zero").unwrap();
        let cfg = CfgSet::unconditional();
        let failure = scan_with_declarations(
            &[&target],
            &[],
            std::slice::from_ref(&path),
            &selection,
            &Cfgs::unconditional(),
            &[],
            &[],
            parse_declarations_parallel,
            None,
            |_worker| Err(std::io::Error::other("injected discovery thread refusal")),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("injected discovery thread refusal"));
        let files = [(path.as_path(), &cfg, "subject"), (root, &cfg, "subject")];
        let failure = parse_declarations_with_workers(
            &files,
            || Ok(NonZero::new(2).unwrap()),
            |_, _, _| panic!("parsers must not run after native worker refusal"),
            |_| Err(std::io::Error::other("injected discovery thread refusal")),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("injected discovery thread refusal"));
    }

    #[test]
    fn declaration_cache_returns_parse_failures_without_retaining_a_partial_entry() {
        let cache = Mutex::default();
        let cfg = CfgSet::unconditional();
        let failure = cached_declarations_with(&cache, &[(Utf8Path::new("lib.rs"), &cfg, "subject")], |_, _| {
            Err(error!("injected declaration parse failure"))
        })
        .unwrap_err();
        assert_eq!(failure.message(), "injected declaration parse failure");
        assert!(cache.lock().unwrap().is_empty());
    }

    #[test]
    fn skipped_declarations_are_retried_before_caching_recovered_evidence() {
        use crate::discover::digest;

        let cache = Mutex::default();
        let cfg = CfgSet::unconditional();
        let path = Utf8Path::new("lib.rs");
        let files = [(path, &cfg, "subject")];
        let parses = AtomicUsize::new(0);
        for attempt in 0..3 {
            let evidence = cached_declarations_with(&cache, &files, |path, _| {
                if parses.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(DeclarationOutcome::Skipped(path.to_owned(), "temporarily unreadable".into()))
                } else {
                    Ok(DeclarationOutcome::Declared(
                        path.to_owned(),
                        Vec::new(),
                        Box::default(),
                        Vec::new(),
                        digest(b"mod child;"),
                    ))
                }
            })
            .unwrap();
            if attempt == 0 {
                assert_eq!(evidence.skipped, [(path.to_owned(), "temporarily unreadable".into())]);
                assert!(evidence.digests.is_empty());
                assert!(cache.lock().unwrap().is_empty());
            } else {
                assert_eq!(evidence.skipped, [] as [(Utf8PathBuf, String); 0]);
                assert_eq!(evidence.digests, HashMap::from_iter([(path.to_owned(), digest(b"mod child;"))]));
            }
        }
        assert_eq!(parses.load(Ordering::Relaxed), 2);
    }

    #[cfg(any(unix, windows))]
    fn non_unicode_name() -> OsString {
        #[cfg(unix)]
        {
            OsString::from_vec(b"native-\xff".to_vec())
        }
        #[cfg(windows)]
        {
            OsString::from_wide(&[110, 97, 116, 105, 118, 101, 45, 0xd800])
        }
    }

    #[cfg(any(unix, windows))]
    fn link_directory(target: &std::path::Path, link: &Utf8Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(target, link).unwrap();
    }

    #[test]
    #[cfg(all(feature = "system-tests", any(unix, windows)))]
    fn selected_declarations_return_unrepresentable_native_module_paths_without_panicking() {
        let text = "#[path = \"linked/child.rs\"] mod child;\n";
        let (directory, root) = crate::fixtures::private_crate_dir("declaration-native-path-", text);
        let native = directory.path().join(non_unicode_name());
        fs::create_dir(&native).unwrap();
        fs::write(native.join("child.rs"), "pub fn child() {}\n").unwrap();
        link_directory(&native, &root.join("src/linked"));
        let target = TargetFile {
            path: "src/lib.rs".into(),
            absolute: root.join("src/lib.rs"),
            package: "subject".into(),
            source: Some(text.into()),
        };
        let parsed = SourceFile::parse(target.absolute.as_str(), text.into()).unwrap();
        let failure = selected_declarations(&target, &parsed, &CfgSet::unconditional(), None)
            .expect_err("physical module resolution rejects a non-UTF-8 link target");
        assert!(failure.to_string().contains("UTF-8"), "{failure}");
    }

    #[test]
    #[cfg(all(feature = "system-tests", any(unix, windows)))]
    fn external_input_discovery_returns_both_workspace_and_package_path_resolution_errors() {
        let directory = crate::testing::private_system_tempdir("external-native-path-");
        let container = Utf8Path::from_path(directory.path()).unwrap();
        let root = container.join("project");
        let foreign = container.join("foreign");
        write(
            &root,
            "Cargo.toml",
            "[package]\nname='project'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nforeign={path='../foreign'}\n[workspace]\n",
        );
        write(&root, "src/lib.rs", "pub fn value() {}\n");
        write(
            &foreign,
            "Cargo.toml",
            "[package]\nname='foreign'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
        );
        write(&foreign, "src/lib.rs", "pub fn foreign() {}\n");
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .other_options(vec!["--offline".into()])
            .exec()
            .unwrap();
        let native = directory.path().join(non_unicode_name());
        for changed in [&root, &foreign] {
            fs::rename(changed, &native).unwrap();
            link_directory(&native, changed);
            let failure = external_path_inputs_from_metadata(&metadata, &root)
                .err()
                .expect("physical input resolution rejects a non-UTF-8 link target");
            assert!(failure.to_string().contains("UTF-8"), "{failure}");
            #[cfg(unix)]
            fs::remove_file(changed).unwrap();
            #[cfg(windows)]
            fs::remove_dir(changed).unwrap();
            fs::rename(&native, changed).unwrap();
        }
    }

    #[test]
    fn external_inputs_exclude_registry_and_nested_workspace_packages_and_sort_unique_local_roots() {
        let directory = crate::testing::workdir("external-input-matrix-");
        let container = crate::paths::physical(Utf8Path::from_path(directory.path()).unwrap()).unwrap();
        let root = container.join("workspace");
        let mut metadata = selection_metadata();
        let mut registry = metadata.packages[0].clone();
        registry.source = serde_json::from_str("\"registry+https://github.com/rust-lang/crates.io-index\"").unwrap();
        registry.manifest_path = container.join("registry/Cargo.toml");
        let mut zeta = metadata.packages[0].clone();
        zeta.source = None;
        zeta.manifest_path = container.join("zeta/Cargo.toml");
        let mut alpha = zeta.clone();
        alpha.manifest_path = container.join("alpha/Cargo.toml");
        let mut nested = zeta.clone();
        nested.manifest_path = root.join("nested/Cargo.toml");
        metadata.packages = vec![registry, zeta, nested, alpha.clone(), alpha];
        let inputs = external_path_inputs_from_metadata(&metadata, &root).unwrap();
        assert_eq!(inputs.roots, [container.join("alpha"), container.join("zeta")]);
        assert!(!inputs.has_build_scripts);
    }

    #[test]
    fn killer_discovery_reads_overlapping_native_source_roots_once_in_canonical_order() {
        let (_directory, root) = survivor_nested_workspace();
        let outer = root.join("outer");
        let manifest = fs::read_to_string(outer.join("Cargo.toml")).unwrap();
        fs::write(outer.join("Cargo.toml"), format!("{manifest}\n[lib]\npath='lib.rs'\n")).unwrap();
        fs::rename(outer.join("src/lib.rs"), outer.join("lib.rs")).unwrap();
        for file in ["outer/lib.rs", "outer/inner/src/lib.rs"] {
            let path = root.join(file);
            let source = fs::read_to_string(&path).unwrap();
            fs::write(path, format!("{source}\n#[test] fn same_case() {{}}\n")).unwrap();
        }
        let survey = survey(&root, SelectArgs::default());
        let mut read = Vec::new();
        let killers = survey.killers_with_reader(|path| {
            read.push(path.to_owned());
            fs::read(path)
        });
        let canonical_outer = crate::paths::physical(&root.join("outer/lib.rs")).unwrap();
        let mut expected =
            ["outer/lib.rs", "outer/inner/src/lib.rs", "sibling/src/lib.rs"].map(|file| crate::paths::physical(&root.join(file)).unwrap());
        expected.sort();
        assert_eq!(read, expected);
        assert_eq!(killers.file_for("same_case"), Some(canonical_outer.as_path()));
        assert!(killers.is_complete());
    }

    #[test]
    #[cfg_attr(miri, ignore = "reads native Cargo metadata for a real fixture package")]
    fn survey_selection_reuses_declarations_and_refuses_a_midcampaign_source_change() {
        let (_directory, root) = crate::fixtures::crate_dir("survey-declaration-cache-", "pub fn value() -> i32 { 3 }\n");
        let survey = survey(&root, SelectArgs::default());
        let selection = Selection::parse("literal.int_to_zero").unwrap();
        let mut ordinal = 0;
        assert!(
            !survey
                .scan_excluding(None, &selection, &mut ordinal, None)
                .unwrap()
                .mutants
                .is_empty()
        );
        fs::write(root.join("src/lib.rs"), "pub fn value() -> i32 { 4 }\n").unwrap();
        let _formatted = format!("{survey:?}");
        let failure = survey.scan_excluding(None, &selection, &mut ordinal, None).unwrap_err();
        let changed = failure.source().unwrap().downcast_ref::<SourceChanged>().unwrap();
        assert_eq!(changed.path, Utf8Path::new("src/lib.rs"));
    }

    #[test]
    fn declaration_evidence_reuses_package_inputs_without_hiding_supplied_source_edits() {
        let path = Utf8Path::new("lib.rs");
        let original = "pub fn value() -> i32 { 7 }";
        let edited = "pub fn value() -> i32 { 8 }";
        let cfg = CfgSet::unconditional();
        let declarations = [(path, &cfg, "shared")];
        let cache = Mutex::default();
        // Reads follow the scoped worker join; this count is not an in-flight result signal.
        let parses = AtomicUsize::new(0);
        for _consumer in 0..3 {
            let evidence = cached_declarations_with(&cache, &declarations, |path, cfg| {
                let _previous = parses.fetch_add(1, Ordering::Relaxed);
                let source = SourceFile::parse(path.as_str(), original.to_owned()).unwrap();
                declaration_of_source(path, &source, cfg, |_, _, _| Ok(Vec::new()))
            })
            .unwrap();
            assert_eq!(evidence.digests[path], crate::discover::digest(original.as_bytes()));
        }
        assert_eq!(parses.load(Ordering::Relaxed), 1);
        let target = TargetFile {
            path: "lib.rs".into(),
            absolute: path.to_owned(),
            package: "shared".into(),
            source: Some(original.into()),
        };
        let unchanged = SourceFile::parse(path.as_str(), original.into()).unwrap();
        let DeclarationOutcome::Declared(_, _, _, _, digest) = selected_declarations(&target, &unchanged, &cfg, Some(&cache)).unwrap()
        else {
            panic!("the supplied source is valid Rust");
        };
        assert_eq!(digest, crate::discover::digest(original.as_bytes()));
        let changed_source = SourceFile::parse(path.as_str(), edited.into()).unwrap();
        let failure = selected_declarations(&target, &changed_source, &cfg, Some(&cache)).unwrap_err();
        let changed = failure.source().unwrap().downcast_ref::<SourceChanged>().unwrap();
        assert_eq!(changed.path, Utf8Path::new("lib.rs"));
        let other_package = [(path, &cfg, "other")];
        let evidence = cached_declarations_with(&cache, &other_package, |path, cfg| {
            let _previous = parses.fetch_add(1, Ordering::Relaxed);
            let source = SourceFile::parse(path.as_str(), edited.to_owned()).unwrap();
            declaration_of_source(path, &source, cfg, |_, _, _| Ok(Vec::new()))
        })
        .unwrap();
        assert_eq!(parses.load(Ordering::Relaxed), 2);
        assert_eq!(evidence.digests[path], crate::discover::digest(edited.as_bytes()));
        let retained = cached_declarations_with(&cache, &declarations, |_, _| {
            panic!("another package's edit must not replace the retained package evidence")
        })
        .unwrap();
        assert_eq!(retained.digests[path], crate::discover::digest(original.as_bytes()));
    }

    /// The name a test gives a file it wants a phase-1 survey worker to panic on.
    ///
    /// Injected by name rather than by an armed flag so that nothing has to be disarmed and no
    /// other test running at the same time can trip it.
    const PANIC_PROBE: &str = "gamma_panic_probe.rs";

    #[test]
    fn recovered_trait_walk_descends_through_active_nested_modules() {
        let syntax = parse_file(
            "mod nested { struct S; trait Active {} impl Active for S {} }
             #[cfg(any())] mod inactive { struct S; impl Hidden for S {} }",
        )
        .unwrap();
        assert_eq!(
            TraitImplementations::collect(&syntax, &CfgSet::parse("")),
            once("Active".into()).collect()
        );
    }

    #[test]
    fn recovered_component_indices_distinguish_cycles_from_forward_only_edges() {
        assert_eq!(strongly_connected_components(&[vec![1], vec![0], vec![3], vec![]]), [0, 0, 2, 1]);
    }

    #[test]
    fn recovered_population_roots_require_selected_files_or_declarations_of_mutated_packages() {
        let cfg = CfgSet::default();
        let files = ["selected.rs", "other.rs"].map(|path| TargetFile {
            path: path.into(),
            absolute: path.into(),
            package: "alpha".into(),
            source: None,
        });
        let declarations = [
            (Utf8Path::new("lib.rs"), &cfg, "alpha"),
            (Utf8Path::new("foreign.rs"), &cfg, "beta"),
            (Utf8Path::new("unrooted.rs"), &cfg, "alpha"),
        ];
        let roots = ["lib.rs", "selected.rs", "foreign.rs", "absent.rs"].map(Utf8PathBuf::from);
        assert_eq!(
            population_roots(&files.iter().collect::<Vec<_>>(), &declarations, &roots, modules::identity),
            [Utf8PathBuf::from("lib.rs"), Utf8PathBuf::from("selected.rs")]
        );
        assert_eq!(population_roots(&[], &declarations, &roots, modules::identity).len(), 0);
    }

    #[test]
    fn recovered_declaration_gather_restores_input_error_precedence() {
        let cfg = CfgSet::default();
        let files = [(Utf8Path::new("z.rs"), &cfg, "z"), (Utf8Path::new("a.rs"), &cfg, "a")];
        let error = gather_declarations(&files, vec![(1, Err(error!("later input"))), (0, Err(error!("first input")))]).unwrap_err();
        assert_eq!(error.message(), "first input");
    }

    #[test]
    fn recovered_declaration_empty_input_does_not_query_native_parallelism() {
        let parsed = parse_declarations_with_parser(
            &[],
            || panic!("an empty scan must not query CPUs"),
            |_, _| panic!("an empty scan must not parse"),
        )
        .unwrap();
        assert!(parsed.declared.is_empty());
        assert_eq!(parsed.skipped.len(), 0);
        assert!(parsed.defaults.is_empty());
    }

    #[test]
    fn recovered_declaration_cpu_fallback_is_serial_but_two_cpus_admit_two_workers() {
        let cfg = CfgSet::default();
        let files = [(Utf8Path::new("a.rs"), &cfg, "a"), (Utf8Path::new("z.rs"), &cfg, "z")];
        let caller = thread::current().id();
        let fallback = Mutex::new(Vec::new());
        parse_declarations_with_parser(
            &files,
            || Err(std::io::Error::other("unavailable")),
            |path, _| {
                fallback.lock().unwrap().push(thread::current().id());
                Ok(DeclarationOutcome::Skipped(path.to_owned(), path.to_string()))
            },
        )
        .unwrap();
        assert_eq!(fallback.into_inner().unwrap(), [caller, caller]);

        let mut admitted = Vec::new();
        let parsed = parse_declarations_with_workers(
            &files,
            || Ok(NonZero::new(2).unwrap()),
            |path, _, _| {
                assert_ne!(thread::current().id(), caller);
                Ok(DeclarationOutcome::Skipped(path.to_owned(), path.to_string()))
            },
            |worker| {
                admitted.push(worker);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(admitted, [0, 1]);
        assert_eq!(
            parsed.skipped.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(),
            ["a.rs", "z.rs"]
        );
        assert_eq!(parsed.incomplete_packages, ["a".into(), "z".into()].into_iter().collect());
    }

    #[test]
    fn recovered_declaration_skips_follow_path_order_not_input_order() {
        let cfg = CfgSet::default();
        let files = [(Utf8Path::new("z.rs"), &cfg, "z"), (Utf8Path::new("a.rs"), &cfg, "a")];
        let parsed = parse_declarations_with_parser(
            &files,
            || Ok(NonZero::new(1).unwrap()),
            |path, _| Ok(DeclarationOutcome::Skipped(path.to_owned(), format!("skip {path}"))),
        )
        .unwrap();
        assert_eq!(
            parsed.skipped,
            [
                (Utf8PathBuf::from("a.rs"), "skip a.rs".into()),
                (Utf8PathBuf::from("z.rs"), "skip z.rs".into())
            ]
        );
    }

    #[test]
    fn recovered_merged_defaults_withhold_negative_evidence_for_both_skip_sources() {
        for declaration_skip in [false, true] {
            let source = parse_file("pub struct Error;").unwrap();
            let defaults = collect::Defaults::of(&source);
            assert!(defaults.lacks_error_default("Error"));
            let incomplete: HashSet<String> = if declaration_skip {
                ["alpha".into(), "unindexed".into()].into_iter().collect()
            } else {
                HashSet::default()
            };
            let shared = Shared {
                cache: None,
                next: AtomicUsize::new(0),
                partials: Mutex::new(vec![once(("alpha".into(), defaults)).collect()]),
                skipped: Mutex::new(if declaration_skip { Vec::new() } else { vec![(0, "skip".into())] }),
                barrier: Barrier::new(1),
                defaults: OnceLock::new(),
                incomplete_packages: &incomplete,
                named: Mutex::new(Vec::new()),
                roots: &[],
                resource_dependencies: &[],
            };
            let target = TargetFile {
                path: "lib.rs".into(),
                absolute: "lib.rs".into(),
                package: "alpha".into(),
                source: None,
            };
            let merged = shared.merged_defaults(&[&target]);
            assert!(
                !merged.contains_key("unindexed"),
                "an unindexed skipped package must not acquire declaration evidence"
            );
            assert!(
                !merged["alpha"].lacks_error_default("Error"),
                "declaration skip: {declaration_skip}"
            );
            let partials_empty = shared
                .partials
                .lock()
                .expect("only plain partial-result updates occur under this lock")
                .is_empty();
            assert!(partials_empty);
        }
    }

    #[test]
    fn recovered_merged_defaults_share_dependency_helpers_without_merging_nominal_type_indexes() {
        let app_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("memory/app/lib.rs");
        let dependency_root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("memory/dependency/lib.rs");
        let cfg = CfgSet::unconditional();
        let app = "use helpers::width;
        fn visible_width(text: &str) -> usize { width(text) }
        pub fn equalize(left: &mut Vec<String>, right: &mut Vec<String>) {
            let target = left.len().max(right.len());
            while left.len() < target {
                let width = visible_width(&left[0]);
                left.insert(left.len() - 1, format!(\"│{}│\", \" \".repeat(width.saturating_sub(2))));
            }
        }";
        let dependency = "pub struct Foreign; pub fn width(_text: &str) -> usize { 3 }";
        let source = SourceFile::parse("app.rs", app.to_owned()).unwrap();
        let roots = [app_root.clone(), dependency_root.clone()];
        let dependencies = [collect::ResourceDependency {
            crate_root: app_root.to_string(),
            import_name: "helpers".into(),
            package_id: "dependency 1.0.0".into(),
            package_name: "dependency".into(),
            version: "1.0.0".into(),
            source: String::new(),
            features: Vec::new(),
            registry_closure: false,
            library_root: Some(dependency_root.to_string()),
        }];
        let target = TargetFile {
            path: "app.rs".into(),
            absolute: app_root.clone(),
            package: "app".into(),
            source: None,
        };
        for include_dependency in [false, true] {
            let mut partial: HashMap<String, collect::Defaults> = once((
                "app".into(),
                collect::Defaults::of_source_in(&parse_file(app).unwrap(), &cfg, app_root.as_str()),
            ))
            .collect();
            if include_dependency {
                partial.insert(
                    "dependency".into(),
                    collect::Defaults::of_source_in(&parse_file(dependency).unwrap(), &cfg, dependency_root.as_str()),
                );
            }
            let shared = Shared {
                cache: None,
                resource_dependencies: &dependencies,
                named: Mutex::new(vec![(app_root.clone(), Vec::new()), (dependency_root.clone(), Vec::new())]),
                roots: &roots,
                next: AtomicUsize::new(0),
                partials: Mutex::new(vec![partial]),
                skipped: Mutex::new(Vec::new()),
                barrier: Barrier::new(1),
                defaults: OnceLock::new(),
                incomplete_packages: &HashSet::default(),
            };
            let merged = shared.merged_defaults(&[&target]);
            assert!(!merged["app"].defines("Foreign"));
            let candidates = collect::collect_with(&source, &Selection::parse("stmt.delete_call").unwrap(), &cfg, &merged["app"]);
            let deletions = candidates
                .iter()
                .filter(|candidate| source.slice(&candidate.span).starts_with("left.insert"))
                .count();
            assert_eq!(
                deletions,
                usize::from(!include_dependency),
                "dependency evidence: {include_dependency}"
            );
        }
    }

    #[test]
    fn recovered_library_inventory_deduplicates_targets_and_recognizes_mixed_kinds() {
        let mut metadata: Metadata = from_str(include_str!("../../tests/fixtures/correctness/resource-dependencies.json")).unwrap();
        let package = metadata
            .packages
            .iter_mut()
            .find(|package| package.name.as_str() == "alpha")
            .unwrap();
        let mut library = package.targets.iter().find(|target| target_is_library(target)).unwrap().clone();
        library.kind = vec![TargetKind::Bin, TargetKind::Lib];
        assert!(target_is_library(&library));
        package.targets.push(library.clone());
        let tests = library_tests(&metadata);
        assert_eq!(
            tests
                .iter()
                .filter(|test| test.package == "alpha" && test.target == library.name)
                .count(),
            1
        );
    }

    #[test]
    fn survivor_every_item_kind_retains_the_attributes_that_disable_its_configuration() {
        let cfg = CfgSet::parse("");
        assert!(cfg.holds_for(&[]));
        for declaration in [
            "const C: i32 = 1;",
            "enum E { A }",
            "extern crate core;",
            "fn f() {}",
            "unsafe extern \"C\" { fn f(); }",
            "impl S {}",
            "make!();",
            "mod m {}",
            "static S: i32 = 1;",
            "struct S;",
            "trait T {}",
            "trait T = Send;",
            "type T = i32;",
            "union U { x: i32 }",
            "use core::fmt;",
        ] {
            let item: Item = parse_str(&format!("#[cfg(any())] {declaration}")).unwrap();
            let attributes = item_attributes(&item);
            assert_eq!(attributes.len(), 1, "{declaration}");
            assert!(!cfg.holds_for(attributes), "{declaration}");
        }
    }

    #[test]
    fn survivor_diff_extents_preserve_the_last_line_and_saturate_both_endpoints_without_allocating_source() {
        let maximum = usize::try_from(u32::MAX).expect("supported targets have at least 32-bit usize");
        let file = Utf8Path::new("src/lib.rs");
        let changed = |line: u32| Diff::parse(&format!("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -0,0 +{line},1 @@\n+changed\n"));
        let last = changed(u32::MAX);
        let previous = changed(u32::MAX - 1);
        for (line, end_line, touches_previous, touches_last) in [
            (maximum - 1, maximum - 1, true, false),
            (maximum, maximum, false, true),
            (maximum - 1, maximum, true, true),
        ] {
            let (start, end) = diff_extent(line, end_line);
            assert_eq!(previous.touches(file, start, end), touches_previous);
            assert_eq!(last.touches(file, start, end), touches_last);
        }
        if let Some(beyond) = maximum.checked_add(1) {
            let (start, end) = diff_extent(beyond, beyond);
            assert!(
                !previous.touches(file, start, end),
                "a saturated start must not admit the previous changed line"
            );
            assert!(
                last.touches(file, start, end),
                "a saturated end must still admit the final representable changed line"
            );
            let (start, end) = diff_extent(maximum - 1, beyond);
            assert!(previous.touches(file, start, end));
            assert!(
                last.touches(file, start, end),
                "an overflowing end must not shrink an otherwise valid extent"
            );
        }
    }

    #[test]
    fn survivor_child_discovery_index_can_reach_the_u32_boundary_without_premature_overflow() {
        let edges = [vec![1], vec![2], vec![1, 3], vec![]];
        assert_eq!(strongly_connected_components(&edges), [2, 1, 1, 0]);
        for (current, expected) in [(u32::MAX - 1, u32::MAX), (u32::MAX - 2, u32::MAX - 1)] {
            assert_eq!(next_discovery_index(current), expected);
        }
    }

    #[test]
    fn survivor_declaration_batches_retain_every_path_sort_results_and_propagate_read_errors() {
        let directory = crate::testing::workdir("declaration-survivors-");
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let a = root.join("a.rs");
        let z = root.join("z.rs");
        fs::write(&a, "mod first;").unwrap();
        fs::write(&z, "mod last;").unwrap();
        let cfg = CfgSet::default();
        let empty = parse_declarations_parallel(&[]).unwrap();
        assert!(empty.declared.is_empty());
        assert!(empty.defaults.is_empty());
        for files in [
            vec![(a.as_path(), &cfg, "a")],
            vec![(z.as_path(), &cfg, "z"), (a.as_path(), &cfg, "a")],
        ] {
            let result = parse_declarations_parallel(&files).unwrap();
            let expected = if files.len() == 1 {
                vec![a.as_path()]
            } else {
                vec![a.as_path(), z.as_path()]
            };
            assert_eq!(result.declared.iter().map(|(path, _)| path.as_path()).collect::<Vec<_>>(), expected);
            assert_eq!(result.defaults.len(), files.len());
            assert_eq!(result.skipped.len(), 0);
        }
        let missing = root.join("missing.rs");
        let result = parse_declarations_parallel(&[(a.as_path(), &cfg, "a"), (missing.as_path(), &cfg, "a")]);
        let Err(failure) = result else {
            panic!("missing declaration source must fail");
        };
        assert!(failure.to_string().contains("missing.rs"));
        let result = parse_declarations_of(&missing, &cfg);
        assert_eq!(result.unwrap_err().to_string(), failure.to_string());
    }

    #[test]
    fn standalone_ownership_uses_resolved_macro_evidence() {
        let root = Utf8PathBuf::from("synthetic/src/lib.rs");
        let cfg = CfgSet::parse("");
        let inventory = |declared| Declarations {
            digests: HashMap::default(),
            named: Vec::new(),
            declared,
            skipped: Vec::new(),
            defaults: HashMap::default(),
            incomplete_packages: HashSet::default(),
        };
        for source in [
            "use std::fmt;",
            "fn f() { println!(\"hello\"); }",
            "use std::fmt; fn f() { println!(\"hello\"); }",
            "#[cfg(any())] mod not_present;",
            "#[cfg(test)] mod not_present;",
            "use external::*; #[cfg(any())] mod not_present;",
        ] {
            let ast = syn::parse_file(source).unwrap();
            let declarations = modules::declarations(&root, &ast, &cfg);
            assert!(
                module_targets_from(core::slice::from_ref(&root), &inventory(vec![(root.clone(), declarations)]))
                    .unwrap()
                    .is_empty(),
                "{source}"
            );
        }

        let included = Utf8PathBuf::from("synthetic/src/imports.rs");
        let declarations = vec![
            (
                root.clone(),
                vec![
                    modules::Declaration {
                        target: Some(included.clone()),
                        kind: modules::DeclarationKind::Inclusion,
                        excluded: false,
                    },
                    modules::Declaration {
                        target: None,
                        kind: modules::DeclarationKind::MacroInvocation,
                        excluded: false,
                    },
                ],
            ),
            (
                included,
                vec![modules::Declaration {
                    target: None,
                    kind: modules::DeclarationKind::MacroScope,
                    excluded: false,
                }],
            ),
        ];
        let error = module_targets_from(core::slice::from_ref(&root), &inventory(declarations))
            .expect_err("included macro imports prevent an ownership proof");
        assert!(error.is_usage());
        assert_eq!(
            error.to_string(),
            "cannot prove that a standalone Rust diff path is unowned: `synthetic/src/lib.rs` contains an unresolved source inclusion"
        );
    }

    #[test]
    fn unresolved_inclusions_cannot_prove_a_standalone_rust_path_is_unowned() {
        let root = Utf8PathBuf::from("synthetic/src/lib.rs");
        for (kind, excluded) in [
            (modules::DeclarationKind::Inclusion, false),
            (modules::DeclarationKind::Inclusion, true),
            (modules::DeclarationKind::Module, false),
            (modules::DeclarationKind::ShadowedModule, false),
        ] {
            let error = module_targets_from(
                core::slice::from_ref(&root),
                &Declarations {
                    digests: HashMap::default(),
                    named: Vec::new(),
                    declared: vec![(
                        root.clone(),
                        vec![
                            modules::Declaration {
                                target: None,
                                kind: modules::DeclarationKind::Module,
                                excluded: true,
                            },
                            modules::Declaration {
                                target: None,
                                kind,
                                excluded,
                            },
                        ],
                    )],
                    skipped: Vec::new(),
                    defaults: HashMap::default(),
                    incomplete_packages: HashSet::default(),
                },
            )
            .expect_err("an unresolved inclusion or live module can own a source outside the inventory");
            assert!(error.is_usage());
            assert_eq!(
                error.to_string(),
                "cannot prove that a standalone Rust diff path is unowned: `synthetic/src/lib.rs` contains an unresolved source inclusion",
                "{kind:?}, excluded={excluded}"
            );
        }
    }

    #[test]
    fn incomplete_declaration_evidence_cannot_prove_a_standalone_rust_path_is_unowned() {
        let result = module_targets_from(
            &[],
            &Declarations {
                digests: HashMap::default(),
                named: Vec::new(),
                declared: Vec::new(),
                skipped: vec![
                    (Utf8PathBuf::from("src/lib\n.rs"), "too deeply nested".into()),
                    (Utf8PathBuf::from("src/main.rs"), "could not parse source".into()),
                ],
                defaults: HashMap::default(),
                incomplete_packages: HashSet::default(),
            },
        );

        let error = result.expect_err("incomplete declaration evidence cannot justify ignoring a Rust path");
        assert!(error.is_usage(), "{error}");
        assert_eq!(
            error.to_string(),
            "cannot prove that a standalone Rust diff path is unowned because declaration analysis was incomplete \
             (src/lib\\n.rs: too deeply nested, src/main.rs: could not parse source)"
        );
    }

    #[test]
    fn ownership_inventory_reports_a_missing_source() {
        let root = Utf8Path::new(env!("CARGO_MANIFEST_DIR"));
        let cfgs = Cfgs::default();
        let missing = root.join("src/discover/missing-ownership-source.rs");
        assert!(!missing.exists());
        let error = declared_module_targets(
            &HashMap::from_iter([("cargo-gamma-lib".to_owned(), vec![missing.clone()])]),
            &HashMap::default(),
            &cfgs,
        )
        .expect_err("missing declaration source cannot prove ownership");
        assert_eq!(error.message(), format!("could not read `{missing}`"));
        assert!(!error.is_usage() && !error.is_skippable(), "{error}");
        let cause = std::error::Error::source(&error).and_then(|cause| cause.downcast_ref::<std::io::Error>());
        assert_eq!(cause.map(std::io::Error::kind), Some(std::io::ErrorKind::NotFound));
    }

    #[test]
    fn an_unscanned_module_may_declare_more_source_files() {
        let root = Utf8PathBuf::from("synthetic/src/lib.rs");
        let source = Utf8PathBuf::from("synthetic/src/outer.rs");
        let target = Utf8PathBuf::from("synthetic/scripts/shared.rs");
        let inventory = |scan_shared, exclude_outer| {
            let mut declared = vec![
                (
                    root.clone(),
                    vec![modules::Declaration {
                        target: Some(source.clone()),
                        kind: modules::DeclarationKind::Module,
                        excluded: exclude_outer,
                    }],
                ),
                (
                    source.clone(),
                    vec![modules::Declaration {
                        target: Some(target.clone()),
                        kind: modules::DeclarationKind::Module,
                        excluded: false,
                    }],
                ),
            ];
            if scan_shared {
                declared.push((target.clone(), Vec::new()));
            }
            Declarations {
                digests: HashMap::default(),
                named: Vec::new(),
                declared,
                skipped: Vec::new(),
                defaults: HashMap::default(),
                incomplete_packages: HashSet::default(),
            }
        };
        let roots = core::slice::from_ref(&root);
        for (scan_shared, exclude_outer) in [(true, false), (false, true)] {
            assert_eq!(
                module_targets_from(roots, &inventory(scan_shared, exclude_outer)).unwrap(),
                HashSet::from_iter([source.clone(), target.clone()])
            );
        }
        let error =
            module_targets_from(roots, &inventory(false, false)).expect_err("an unscanned module can declare more external source files");
        assert!(error.is_usage(), "{error}");
        assert_eq!(
            error.to_string(),
            "cannot prove that a standalone Rust diff path is unowned: `synthetic/src/outer.rs` declares module file \
             `synthetic/scripts/shared.rs`, which is outside the declaration inventory"
        );
    }

    #[test]
    fn source_inclusion_prevents_proving_standalone_ownership() {
        let path = Utf8Path::new("src/lib.rs");
        let cfg = CfgSet::default();
        for code in [
            r#"include!("../scripts/shared.rs");"#,
            r#"fn run() { std::include!(concat!("../scripts/", "shared.rs")); }"#,
        ] {
            let ast = syn::parse_file(code).unwrap();
            let error = ownership_edges(path, &ast, &cfg).expect_err("included Rust can belong to the crate");
            assert!(error.is_usage(), "{error}");
            assert_eq!(
                error.to_string(),
                "cannot prove that a standalone Rust diff path is unowned: `src/lib.rs` uses `include!`, whose source path gamma does not resolve"
            );
        }
        let ast = syn::parse_file(r#"const TEXT: &str = include_str!("README.md");"#).unwrap();
        assert!(ownership_edges(path, &ast, &cfg).unwrap().is_empty());
    }

    #[test]
    fn conditional_module_paths_are_reported_as_incomplete_ownership_evidence() {
        let ast = syn::parse_file(r#"#[cfg_attr(windows, path = "../../../scripts/shared.rs")] mod shared;"#).unwrap();
        let error = ownership_edges(Utf8Path::new("src/lib\n.rs"), &ast, &CfgSet::default())
            .expect_err("an unevaluated path attribute can redirect ownership");
        assert!(error.is_usage(), "{error}");
        assert_eq!(
            error.to_string(),
            "cannot prove that a standalone Rust diff path is unowned: `src/lib\\n.rs` has a module with a conditional \
             `#[path]` that gamma cannot resolve"
        );
    }

    #[test]
    fn block_local_module_prevents_proving_standalone_ownership() {
        let ast = syn::parse_file(r#"fn run() { #[path = "../../../scripts/shared.rs"] mod shared; }"#).unwrap();
        let error = ownership_edges(Utf8Path::new("src/lib\x1b.rs"), &ast, &CfgSet::default())
            .expect_err("a block-local module can own a file outside the package");
        assert!(error.is_usage(), "{error}");
        assert_eq!(
            error.to_string(),
            "cannot prove that a standalone Rust diff path is unowned: `src/lib\\e.rs` declares `mod shared;` inside a block; \
             gamma cannot resolve its source path there"
        );
    }

    #[test]
    fn survivor_multiple_include_patterns_are_alternatives_not_requirements() {
        let args = SelectArgs {
            files: vec!["src/one.rs".to_owned(), "src/two.rs".to_owned()],
            ..SelectArgs::default()
        };
        assert!(is_included(Utf8Path::new("src/one.rs"), &args));
        assert!(is_included(Utf8Path::new("src/two.rs"), &args));
        assert!(!is_included(Utf8Path::new("src/three.rs"), &args));
    }

    #[test]
    fn survivor_declaration_parser_keeps_single_file_or_single_cpu_work_on_the_calling_thread() {
        let root = Utf8Path::new("synthetic/declarations");
        let first = root.join("first.rs");
        let second = root.join("second.rs");
        let cfg = CfgSet::default();
        let files = [(first.as_path(), &cfg, "first"), (second.as_path(), &cfg, "second")];
        let caller = thread::current().id();
        for (count, available) in [(1, 4), (2, 1)] {
            let observed = std::sync::Mutex::new(Vec::new());
            let parsed = parse_declarations_with_parser(
                &files[..count],
                || Ok(NonZero::new(available).expect("the fixture supplies a positive CPU count")),
                |path, _configuration| {
                    observed
                        .lock()
                        .expect("no observer can panic while holding this lock")
                        .push((path.to_owned(), thread::current().id()));
                    Ok(DeclarationOutcome::Declared(
                        path.to_owned(),
                        Vec::new(),
                        Box::default(),
                        Vec::new(),
                        String::new(),
                    ))
                },
            )
            .expect("the controlled parser returns declarations under the selected worker budget");
            assert_eq!(parsed.declared.len(), count);
            assert_eq!(
                parsed.declared.iter().map(|(path, _)| path.as_path()).collect::<Vec<_>>(),
                files[..count].iter().map(|(path, _, _)| *path).collect::<Vec<_>>()
            );
            assert_eq!(parsed.skipped.len(), 0);
            let observed = observed.into_inner().expect("the observer never panics under its lock");
            assert_eq!(observed.len(), count);
            assert!(
                observed.iter().all(|(_, worker)| *worker == caller),
                "one file or one available CPU must not create unnecessary native worker threads: {observed:?}"
            );
            assert_eq!(
                observed.iter().map(|(path, _)| path.as_path()).collect::<Vec<_>>(),
                files[..count].iter().map(|(path, _, _)| *path).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn survivor_parallel_declarations_claim_the_first_file_and_retain_real_read_failures() {
        let directory = crate::testing::workdir("parallel-declarations-");
        let root = Utf8Path::from_path(directory.path()).expect("fixture paths are UTF-8");
        let first = root.join("first.rs");
        let second = root.join("second.rs");
        fs::write(&first, "mod first_child;").expect("fixture is writable");
        fs::write(&second, "mod second_child;").expect("fixture is writable");
        let cfg = CfgSet::default();
        let files = [(first.as_path(), &cfg, "first"), (second.as_path(), &cfg, "second")];
        for available in [None, Some(1), Some(2), Some(4)] {
            let parsed = parse_declarations_with_parallelism(&files, || {
                available
                    .and_then(NonZero::new)
                    .ok_or_else(|| std::io::Error::other("parallelism unavailable"))
            })
            .expect("both actual source files parse");
            assert_eq!(parsed.declared.iter().map(|(path, _)| path).collect::<Vec<_>>(), [&first, &second]);
            assert!(parsed.defaults.contains_key("first"));
            assert!(parsed.defaults.contains_key("second"));
        }
        fs::remove_file(&first).expect("the first source exists");
        let result = parse_declarations_with_parallelism(&files, || Ok(NonZero::new(2).expect("two is nonzero")));
        let Err(failure) = result else {
            panic!("a missing first file must not silently disappear from the parallel scan");
        };
        assert!(failure.to_string().contains("first.rs"), "{failure}");
    }

    #[test]
    fn survivor_scan_supplies_only_sorted_unselected_declarations_and_propagates_their_read_error() {
        let directory = crate::testing::workdir("scan-extra-declarations-");
        let root = Utf8Path::from_path(directory.path()).expect("fixture paths are UTF-8");
        let selected = root.join("selected.rs");
        let a = root.join("a.rs");
        let z = root.join("z.rs");
        fs::write(&selected, "pub fn value() -> i32 { 1 }").expect("fixture is writable");
        fs::write(&a, "mod a_child;").expect("fixture is writable");
        fs::write(&z, "mod z_child;").expect("fixture is writable");
        let cfg = CfgSet::default();
        let declarations = [(z.as_path(), &cfg, "p"), (selected.as_path(), &cfg, "p"), (a.as_path(), &cfg, "p")];
        let target = TargetFile {
            path: "selected.rs".into(),
            absolute: selected.clone(),
            package: "p".to_owned(),
            source: None,
        };
        let selection = Selection::parse("literal.int_decrement").expect("a registered mutator");
        let scanned = scan_with_declarations(
            &[&target],
            &declarations,
            &[],
            &selection,
            &Cfgs::unconditional(),
            &[],
            &[],
            |extras| {
                assert_eq!(
                    extras.iter().map(|(path, _, _)| *path).collect::<Vec<_>>(),
                    [a.as_path(), z.as_path()]
                );
                parse_declarations_parallel(extras)
            },
            None,
            |_worker| Ok(()),
        )
        .expect("selected and unselected source files parse");
        assert!(!scanned.mutants.is_empty());
        fs::remove_file(&a).expect("the first extra source exists");
        let result = scan(&[&target], &declarations, &[], &selection, &Cfgs::unconditional(), &[]);
        let Err(failure) = result else {
            panic!("an unreadable declaration file must fail the selected-file scan");
        };
        assert!(failure.to_string().contains("a.rs"), "{failure}");
    }

    #[test]
    fn survivor_worker_error_selection_uses_input_order_even_when_completion_order_is_reversed() {
        for order in [[2, 0, 1], [0, 2, 1], [1, 2, 0]] {
            let mut failure = None;
            for at in order {
                retain_first_failure(&mut failure, at, error!("scripted parser failure {at}"));
            }
            let (at, failure) = failure.expect("three controlled errors were provided");
            assert_eq!(at, 0);
            assert_eq!(failure.message(), "scripted parser failure 0");
        }
    }

    #[test]
    fn empty_trait_exclusions_accept_an_empty_workspace() {
        validate_trait_exclusions(&[], &[], &Cfgs::unconditional()).expect("no exclusions require no implementation evidence");
    }

    #[test]
    fn survivor_trait_exclusions_skip_only_supported_parse_limits_and_ignore_inactive_implementations() {
        let directory = crate::testing::workdir("trait-exclusion-errors-");
        let root = Utf8Path::from_path(directory.path()).expect("fixture paths are UTF-8");
        let source = root.join("source.rs");
        let missing = root.join("missing.rs");
        let target = |absolute: Utf8PathBuf| TargetFile {
            path: absolute.file_name().expect("a fixture filename").into(),
            absolute,
            package: "p".to_owned(),
            source: None,
        };
        let packages = std::iter::once(("p".to_owned(), Vec::<String>::new())).collect();
        let cfgs = Cfgs::new(&CfgSet::parse(""), &packages);
        let excluded = ["Visible".to_owned()];
        fs::write(&source, "struct S; impl Visible for S {}").expect("fixture is writable");
        validate_trait_exclusions(&excluded, &[target(source.clone())], &cfgs).expect("a real implementation is recognized");
        let failure = validate_trait_exclusions(&excluded, &[target(missing.clone())], &cfgs)
            .expect_err("ordinary read failures must not be treated as a parser limitation");
        assert!(failure.to_string().contains("missing.rs"), "{failure}");
        let deep = format!("fn deep() -> i32 {{ {}1{} }}", "(".repeat(512), ")".repeat(512));
        fs::write(&source, &deep).expect("fixture is writable");
        let failure = validate_trait_exclusions(&excluded, &[target(source.clone())], &cfgs)
            .expect_err("a skipped file supplies no trait implementation evidence");
        assert!(failure.to_string().contains("exclude-trait-impl"), "{failure}");
        assert!(!failure.to_string().contains("nests deeper"), "{failure}");
        fs::write(&source, "#[cfg(any())] impl Visible for S {}").expect("fixture is writable");
        validate_trait_exclusions(&excluded, &[target(source.clone())], &cfgs)
            .expect_err("an inactive implementation does not validate a requested exclusion");
        fs::write(&source, "impl Visible for S {}").expect("fixture is writable");
        validate_trait_exclusions(&excluded, &[target(source), target(missing)], &cfgs)
            .expect("once all exclusions are proven, unrelated unreadable files are not scanned");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn survivor_native_non_utf8_source_names_are_errors_but_non_source_names_are_ignored() {
        let directory = crate::testing::workdir("native-source-name-");
        let root = Utf8Path::from_path(directory.path()).expect("fixture roots are UTF-8");
        fs::write(root.join("valid.rs"), "fn valid() {}").expect("fixture is writable");
        #[cfg(windows)]
        let odd = std::ffi::OsString::from_wide(&[0xd800, 46, 114, 115]);
        #[cfg(unix)]
        let odd = std::ffi::OsString::from_vec(vec![0xff, b'.', b'r', b's']);
        let path = directory.path().join(odd);
        fs::write(&path, "fn unnamed() {}").expect("the native filesystem accepts this filename");
        let failure = walk_rust_files(root).expect_err("an unnameable Rust source is not silently discarded");
        assert!(failure.to_string().contains("not UTF-8"), "{failure}");
        fs::rename(&path, path.with_extension("txt")).expect("the native file can be renamed");
        assert_eq!(
            walk_rust_files(root).expect("non-source names do not enter the population"),
            [root.join("valid.rs")]
        );
    }

    fn survivor_nested_workspace() -> (TempDir, Utf8PathBuf) {
        let directory = crate::testing::workdir("survey-nested-members-");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("fixture paths are UTF-8");
        crate::testing::write_project(
            root.as_std_path(),
            &[(
                "Cargo.toml",
                "[workspace]\nmembers = [\"outer\", \"outer/inner\", \"sibling\"]\nresolver = \"2\"\n",
            )],
        );
        for (path, name) in [("outer", "outer"), ("outer/inner", "inner"), ("sibling", "sibling")] {
            crate::testing::write_project(
                root.join(path).as_std_path(),
                &[(
                    "Cargo.toml",
                    &format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n"),
                )],
            );
            crate::testing::write_fixture(
                root.join(path).as_std_path(),
                &[(
                    "src/lib.rs",
                    &format!("pub fn value() -> i32 {{ 1 }}\n#[test] fn {name}_case() {{}}\n"),
                )],
            );
        }
        (directory, root)
    }

    #[test]
    fn survivor_owning_package_uses_the_deepest_real_manifest_and_ignores_unrelated_members_in_every_order() {
        let (_directory, root) = survivor_nested_workspace();
        let mut metadata = load_metadata(&root, &FeatureArgs::default()).expect("the offline workspace is valid");
        metadata.packages.sort_by_key(|package| package.manifest_path.components().count());
        for reversed in [false, true] {
            if reversed {
                metadata.packages.reverse();
            }
            for (path, expected) in [
                ("", None),
                ("outside", None),
                ("outer", Some("outer")),
                ("outer/src", Some("outer")),
                ("outer/inner", Some("inner")),
                ("outer/inner/src", Some("inner")),
                ("sibling/src", Some("sibling")),
            ] {
                assert_eq!(owning_package(&metadata, &root.join(path)).as_deref(), expected, "{path}");
            }
        }
    }

    #[test]
    fn survivor_metadata_loading_really_applies_requested_features_to_cargo() {
        let (_directory, root) = survivor_nested_workspace();
        load_metadata(&root, &FeatureArgs::default()).expect("ordinary metadata succeeds");
        let manifest = root.join("outer/Cargo.toml");
        let original = fs::read_to_string(&manifest).expect("fixture manifest exists");
        fs::write(&manifest, format!("{original}\n[features]\nobserved = []\n")).expect("a real feature can be declared");
        load_metadata_using(
            &root,
            &FeatureArgs {
                features: vec!["outer/observed".to_owned()],
                all_features: true,
                no_default_features: true,
            },
            |metadata| {
                let command = metadata.cargo_command();
                let arguments: Vec<_> = command.get_args().map(|argument| argument.to_string_lossy().into_owned()).collect();
                assert!(arguments.iter().any(|argument| argument == "--all-features"), "{arguments:?}");
                assert!(
                    arguments.iter().any(|argument| argument == "--no-default-features"),
                    "{arguments:?}"
                );
                assert!(arguments.iter().any(|argument| argument == "outer/observed"), "{arguments:?}");
                metadata.exec()
            },
        )
        .expect("the observed command executes actual offline metadata for a declared feature");
    }

    #[test]
    fn survivor_killer_discovery_retains_real_test_locations_and_marks_walk_failures_incomplete() {
        let (_directory, root) = survivor_nested_workspace();
        let mut survey = Survey::new(
            &SelectArgs {
                dir: root.clone(),
                ..SelectArgs::default()
            },
            None,
        )
        .expect("the fixture can be surveyed");
        let expected = crate::paths::physical(&root)
            .expect("actual fixture roots can be normalized")
            .join("outer/src/lib.rs");
        let killers = survey.killers();
        assert!(killers.is_complete());
        assert_eq!(killers.file_for("outer_case"), Some(expected.as_path()));
        survey.source_dirs.push(root.join("missing-source-directory"));
        let killers = survey.killers();
        assert!(!killers.is_complete());
        assert_eq!(killers.file_for("outer_case"), Some(expected.as_path()));
    }

    #[test]
    fn survivor_sharding_keeps_source_suppressed_and_settled_mutants_without_charging_them_as_live_work() {
        let (_directory, root) = survivor_nested_workspace();
        fs::write(
            root.join("outer/src/lib.rs"),
            "#[gamma::skip(literal.int_increment, reason = \"source policy\")]\npub fn value() -> i32 { 1 }\n",
        )
        .expect("fixture is writable");
        let mut survey = Survey::new(
            &SelectArgs {
                dir: root,
                ..SelectArgs::default()
            },
            None,
        )
        .expect("the fixture can be surveyed");
        let selection = Selection::parse("all").expect("a valid selection");
        let original = survey.scan(None, &selection, &mut 0).expect("the population scans");
        assert!(original.suppressed > 0);
        let settled = original
            .mutants
            .iter()
            .find(|mutant| mutant.outcome == Outcome::Pending)
            .expect("the fixture has live mutants")
            .id
            .clone();
        survey.settle(std::iter::once((settled.clone(), Outcome::Killed)).collect());
        let whole = survey.scan(None, &selection, &mut 0).expect("the settled population scans");
        let count = NonZeroU32::new(2).expect("two is nonzero");
        let index = 1 - shard_of(&settled, count);
        survey.shard = Survey::shard_slots(&SelectArgs::default(), Some((count.get(), index))).unwrap();
        let sharded = survey.scan(None, &selection, &mut 0).expect("the sharded population scans");
        assert!(
            sharded
                .mutants
                .iter()
                .any(|mutant| mutant.id == settled && mutant.outcome == Outcome::Killed)
        );
        for ignored in whole.mutants.iter().filter(|mutant| mutant.outcome == Outcome::Ignored) {
            assert!(sharded.mutants.iter().any(|mutant| mutant.id == ignored.id));
        }
        let live = |mutants: &[Mutant]| mutants.iter().filter(|mutant| mutant.outcome == Outcome::Pending).count();
        assert_eq!(sharded.sharded_out, live(&whole.mutants) - live(&sharded.mutants));
        assert_eq!(sharded.settled_out, 1);
        assert_eq!(sharded.suppressed, whole.suppressed);
    }

    #[test]
    fn survivor_trait_configuration_continues_after_free_functions_and_does_not_replace_source_suppression() {
        let text = "pub fn free() -> i32 { 7 }\ntrait Excluded { fn chosen() -> i32; }\nstruct S;\n\
            impl Excluded for S {\n\
            #[gamma::skip(literal.int_increment, reason = \"source policy\")]\n\
            fn chosen() -> i32 { 2 }\n}\n";
        let source = SourceFile::parse("source.rs", text.to_owned()).expect("the fixture is valid Rust syntax");
        let cfgs = Cfgs::unconditional();
        let target = TargetFile {
            path: "source.rs".into(),
            absolute: "source.rs".into(),
            package: "p".to_owned(),
            source: None,
        };
        let defaults = collect::Defaults::of_in(source.ast(), cfgs.for_package("p"));
        let selection = Selection::parse("literal.int_increment,literal.int_decrement").expect("registered mutators");
        let parsed = mutate(&target, &source, &selection, &cfgs, &defaults, &["Excluded".to_owned()])
            .expect("configuration and source directives are valid");
        let in_impl = |mutator: &str| {
            parsed
                .mutants
                .iter()
                .find(|mutant| mutant.line == 6 && mutant.mutator.as_ref() == mutator)
                .expect("the implementation has both integer mutants")
        };
        let configured = in_impl("literal.int_decrement");
        assert_eq!(configured.outcome, Outcome::Ignored);
        assert_eq!(
            configured.suppression.as_ref().expect("config suppression exists").channel,
            Channel::Config
        );
        let original = in_impl("literal.int_increment");
        assert_eq!(original.outcome, Outcome::Ignored);
        let suppression = original.suppression.as_ref().expect("source suppression exists");
        assert_eq!(suppression.channel, Channel::Attribute);
        assert_eq!(suppression.reason.as_deref(), Some("source policy"));
        assert_eq!(suppressed_count(&parsed.mutants), 2);
        assert!(
            parsed
                .mutants
                .iter()
                .any(|mutant| mutant.line == 1 && mutant.outcome == Outcome::Pending)
        );
    }

    #[test]
    fn retained_source_restores_only_a_leading_byte_order_mark() {
        let marked = SourceFile::parse("marked.rs", "\u{feff}fn marked() {}\n".to_owned()).expect("marked source parses");
        let plain = SourceFile::parse("plain.rs", "fn plain() {}\n".to_owned()).expect("plain source parses");

        assert_eq!(retained_source(&marked), "\u{feff}fn marked() {}\n");
        assert_eq!(retained_source(&plain), "fn plain() {}\n");
    }

    /// Panics if this is the file a test planted to make a survey worker die mid-phase.
    pub(super) fn panic_probe(path: &Utf8Path) {
        assert!(
            !path.as_str().ends_with(PANIC_PROBE),
            "a survey worker panicking during phase one, on purpose"
        );
    }

    #[test]
    fn excludes_beat_includes() {
        let args = SelectArgs {
            files: vec!["src/**/*.rs".to_owned()],
            exclude_files: vec!["generated.rs".to_owned()],
            ..SelectArgs::default()
        };

        assert!(is_included(Utf8Path::new("src/lexer.rs"), &args));
        assert!(!is_included(Utf8Path::new("src/generated.rs"), &args));
    }

    #[test]
    fn no_include_patterns_means_everything() {
        assert!(is_included(Utf8Path::new("anything.rs"), &SelectArgs::default()));
    }

    #[test]
    fn a_package_reaches_itself() {
        // Otherwise every mutant in a leaf crate would be reported as unreachable by its own tests.
        let (_directory, root) = registry_workspace(false);
        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");
        let reach = reachable(&metadata);

        for (package, reachable_from) in &reach {
            assert!(reachable_from.contains(package), "{package} does not reach itself");
        }
    }

    #[test]
    fn a_dependent_reaches_what_it_depends_on() {
        let (_directory, root) = registry_workspace(false);
        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");
        let reach = reachable(&metadata);

        // The binary crate is deliberately thin and defers everything to the library, so it must
        // reach it; the reverse must not hold, or the filter would never exclude anything here.
        let from_binary = reach.get("cargo-gamma").expect("the binary crate is a workspace member");

        assert!(from_binary.contains("cargo-gamma-lib"), "{from_binary:?}");

        let from_library = reach.get("cargo-gamma-lib").expect("the library is a workspace member");

        assert!(!from_library.contains("cargo-gamma"), "{from_library:?}");
    }

    /// A tiny local graph whose registry package is supplied entirely by embedded directory assets.
    fn registry_workspace(build_script: bool) -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 fixture path");
        crate::testing::write_project(
            root.as_std_path(),
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"library\", \"binary\"]\nresolver = \"2\"\n"),
                (
                    "library/Cargo.toml",
                    "[package]\nname = \"cargo-gamma-lib\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
                     [dependencies]\nblake3 = \"=0.1.0\"\n",
                ),
                ("library/src/lib.rs", "pub fn accepts(value: u32) -> bool { value >= 1 }\n"),
                (
                    "binary/Cargo.toml",
                    "[package]\nname = \"cargo-gamma\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
                     [dependencies]\ncargo-gamma-lib = { path = \"../library\" }\n",
                ),
                ("binary/src/main.rs", "fn main() { assert!(cargo_gamma_lib::accepts(1)); }\n"),
                (
                    "vendor/blake3/Cargo.toml",
                    "[package]\nname = \"blake3\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("vendor/blake3/src/lib.rs", "pub fn marker() {}\n"),
                ("vendor/blake3/.cargo-checksum.json", "{\"files\":{},\"package\":null}\n"),
                (
                    ".cargo/config.toml",
                    "[source.crates-io]\nreplace-with = \"embedded\"\n\
                     [source.embedded]\ndirectory = \"vendor\"\n",
                ),
            ],
        );
        if build_script {
            crate::testing::write_fixture(root.as_std_path(), &[("vendor/blake3/build.rs", "fn main() {}\n")]);
        }

        (directory, root)
    }

    /// Exhaustively checks [`reachable_ids`] against the same breadth-first search the previous
    /// implementation ran per starting node, so the collapse-then-close rewrite is only trusted
    /// once it is shown to answer identically to the algorithm it replaced.
    fn brute_force_reachable(edges: &[Vec<usize>], opaque: &[bool]) -> Vec<HashSet<usize>> {
        let node_count = edges.len();

        (0..node_count)
            .map(|start| {
                let mut seen = vec![false; node_count];
                let mut queue = std::collections::VecDeque::from([start]);
                seen[start] = true;
                let mut hits_opaque = false;

                while let Some(current) = queue.pop_front() {
                    if opaque[current] {
                        hits_opaque = true;
                    }

                    for &neighbor in &edges[current] {
                        if !seen[neighbor] {
                            seen[neighbor] = true;
                            queue.push_back(neighbor);
                        }
                    }
                }

                if hits_opaque {
                    (0..node_count).collect()
                } else {
                    seen.iter()
                        .enumerate()
                        .filter(|(_id, reached)| **reached)
                        .map(|(id, _)| id)
                        .collect()
                }
            })
            .collect()
    }

    /// A minimal, deterministic pseudo-random generator, so the randomized graph test below needs
    /// no external `rand` dependency and reproduces the same graphs on every run.
    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn bitsets_preserve_indices_across_word_boundaries() {
        let expected = [0, 1, 63, 64, 65, 127, 128];
        let mut bits = Bitset::new(129);

        for index in expected {
            bits.set(index);
        }

        assert_eq!(bits.iter_set(), expected);
    }

    #[test]
    fn graph_indices_and_component_ids_begin_at_zero() {
        let comp = strongly_connected_components(&[vec![]]);

        assert_eq!(comp, [0]);

        let reach = reachable_ids(&[vec![]], &[false]);

        assert_eq!(reach[0], std::iter::once(0).collect());
    }

    #[test]
    fn collection_ordering_helpers_sort_and_deduplicate_their_inputs() {
        let file = |path: &str| TargetFile {
            path: Utf8PathBuf::from(path),
            absolute: Utf8PathBuf::from(path),
            package: "p".to_owned(),
            source: None,
        };
        let mut declarations = HashMap::default();
        declarations.insert("p".to_owned(), vec![Utf8PathBuf::from("z.rs"), Utf8PathBuf::from("a.rs")]);
        let mut files = vec![file("z.rs"), file("a.rs")];
        normalize_file_lists(&mut declarations, &mut files);
        assert_eq!(declarations["p"], [Utf8PathBuf::from("a.rs"), Utf8PathBuf::from("z.rs")]);
        assert_eq!(files.iter().map(|file| file.path.as_str()).collect::<Vec<_>>(), ["a.rs", "z.rs"]);

        let duplicate = (Utf8PathBuf::from("b.rs"), "same".to_owned());
        let skips = normalized_skips(vec![duplicate.clone(), (Utf8PathBuf::from("a.rs"), "other".to_owned()), duplicate]);
        assert_eq!(
            skips,
            [
                (Utf8PathBuf::from("a.rs"), "other".to_owned()),
                (Utf8PathBuf::from("b.rs"), "same".to_owned())
            ]
        );

        assert_eq!(sorted([3, 1, 2].into_iter().collect()), [1, 2, 3]);
    }

    #[test]
    fn a_chain_gives_every_node_a_strictly_smaller_id_than_its_predecessor() {
        // 0 -> 1 -> 2 -> 3, no cycles: every node is its own singleton component, and the finish
        // order of a depth-first walk numbers a leaf before the node that points to it.
        let edges = vec![vec![1], vec![2], vec![3], vec![]];
        let comp = strongly_connected_components(&edges);

        assert_ne!(comp[0], comp[1]);
        assert_ne!(comp[1], comp[2]);
        assert_ne!(comp[2], comp[3]);
        assert!(comp[3] < comp[2]);
        assert!(comp[2] < comp[1]);
        assert!(comp[1] < comp[0]);
    }

    #[test]
    fn a_full_cycle_collapses_into_one_component_that_reaches_itself_and_its_own_dependency() {
        // 0 -> 1 -> 2 -> 0 is one strongly connected component; 2 -> 3 means the cycle, as a
        // whole, also reaches the dependency any one of its members can walk to.
        let edges = vec![vec![1], vec![2], vec![0, 3], vec![]];
        let opaque = [false; 4];
        let reach = reachable_ids(&edges, &opaque);

        for member in [0, 1, 2] {
            assert_eq!(reach[member], [0, 1, 2, 3].into_iter().collect::<HashSet<_>>(), "member {member}");
        }

        assert_eq!(reach[3], std::iter::once(3).collect::<HashSet<_>>());
    }

    #[test]
    fn a_dense_graph_matches_the_brute_force_oracle() {
        // A handful of crisscrossing edges and no cycle, curated rather than random so a failure
        // here is easy to reason about by hand.
        let edges = vec![
            vec![1, 2],
            vec![3],
            vec![3, 4],
            vec![5],
            vec![5],
            std::iter::once(6).collect(),
            vec![],
        ];
        let opaque = [false; 7];

        assert_eq!(reachable_ids(&edges, &opaque), brute_force_reachable(&edges, &opaque));
    }

    #[test]
    fn an_opaque_node_taints_itself_and_everything_that_can_reach_it() {
        // 0 -> 1 -> 2, and 2 has an unresolvable path dependency: 2 must reach everything, and so
        // must 0 and 1, since both can reach 2.
        let edges = vec![vec![1], vec![2], vec![]];
        let opaque = [false, false, true];
        let reach = reachable_ids(&edges, &opaque);

        for member in [0, 1, 2] {
            assert_eq!(reach[member], [0, 1, 2].into_iter().collect::<HashSet<_>>(), "member {member}");
        }
    }

    #[test]
    fn an_opaque_member_of_a_cycle_taints_the_whole_component() {
        // 0 <-> 1 form one component; only 1 is directly opaque, but the collapse means neither
        // member can be told apart from the other, so both fall back to reaching every workspace
        // member, exactly as a single opaque node does on its own. Node 2 is untouched: nothing in
        // its own graph, nor anything that can reach it, is opaque.
        let edges = vec![vec![1], vec![0], vec![]];
        let opaque = [false, true, false];
        let reach = reachable_ids(&edges, &opaque);

        assert_eq!(reach[0], [0, 1, 2].into_iter().collect::<HashSet<_>>());
        assert_eq!(reach[1], [0, 1, 2].into_iter().collect::<HashSet<_>>());
        assert_eq!(reach[2], std::iter::once(2).collect::<HashSet<_>>());
    }

    #[test]
    fn randomized_graphs_with_cycles_and_opaque_nodes_match_the_brute_force_oracle() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;

        for trial in 0..200 {
            let node_count = 1 + usize::try_from(xorshift(&mut state) % 12).unwrap_or(0);
            let mut edges: Vec<Vec<usize>> = vec![Vec::new(); node_count];

            for (from, out_edges) in edges.iter_mut().enumerate() {
                for to in 0..node_count {
                    if from != to && xorshift(&mut state).is_multiple_of(3) {
                        out_edges.push(to);
                    }
                }
            }

            let opaque: Vec<bool> = (0..node_count).map(|_| xorshift(&mut state).is_multiple_of(10)).collect();

            assert_eq!(
                reachable_ids(&edges, &opaque),
                brute_force_reachable(&edges, &opaque),
                "trial {trial} with {node_count} nodes: {edges:?}, opaque {opaque:?}"
            );
        }
    }

    #[test]
    fn external_path_dependencies_and_local_build_scripts_are_cache_inputs() {
        let directory = crate::testing::workdir("survey-external-inputs-");
        let container = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 path");
        let root = container.join("workspace");
        let dependency = container.join("dependency");

        crate::testing::write_project(
            root.as_std_path(),
            &[
                (
                    "Cargo.toml",
                    "[workspace]\n\n[package]\nname = \"workspace\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndependency = { path = \"../dependency\" }\n",
                ),
                ("src/lib.rs", "pub fn workspace() {}\n"),
            ],
        );
        crate::testing::write_fixture(
            dependency.as_std_path(),
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"dependency\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("src/lib.rs", "pub fn dependency() {}\n"),
                ("build.rs", "fn main() {}\n"),
            ],
        );

        let inputs = external_path_inputs(&root, &FeatureArgs::default(), &root).expect("metadata");

        assert_eq!(inputs.roots, vec![crate::paths::physical(&dependency).expect("dependency path")]);
        assert!(
            inputs.has_build_scripts,
            "a local build script can read external paths Cargo metadata does not enumerate"
        );

        let survey = Survey::for_build(
            &SelectArgs {
                dir: root,
                ..SelectArgs::default()
            },
            None,
            &CargoOptions::default(),
        )
        .expect("an ordinary survey does not collect cache provenance");

        assert_eq!(survey.external_inputs().len(), 0);
        assert!(!survey.has_untracked_build_script_inputs());
    }

    #[test]
    fn external_input_metadata_honours_every_form_of_feature_selection() {
        let directory = crate::testing::workdir("survey-external-features-");
        let container = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 path");
        let root = container.join("workspace");
        let default_dep = container.join("default-dep");
        let named_dep = container.join("named-dep");

        write(
            &root,
            "Cargo.toml",
            "[workspace]\n\n[package]\nname = \"workspace\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             [features]\ndefault = [\"dep:default-dep\"]\nnamed = [\"dep:named-dep\"]\n\
             [dependencies]\ndefault-dep = { path = \"../default-dep\", optional = true }\n\
             named-dep = { path = \"../named-dep\", optional = true }\n",
        );
        write(&root, "src/lib.rs", "pub fn workspace() {}\n");

        for (path, name) in [(&default_dep, "default-dep"), (&named_dep, "named-dep")] {
            write(
                path,
                "Cargo.toml",
                &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            );
            write(path, "src/lib.rs", "pub fn dependency() {}\n");
        }

        let physical = |path: &Utf8PathBuf| crate::paths::physical(path).expect("physical dependency path");
        let roots = |features: FeatureArgs| external_path_inputs(&root, &features, &root).expect("metadata").roots;

        assert_eq!(roots(FeatureArgs::default()), [physical(&default_dep)]);
        assert_eq!(
            roots(FeatureArgs {
                no_default_features: true,
                ..FeatureArgs::default()
            })
            .len(),
            0
        );
        assert_eq!(
            roots(FeatureArgs {
                no_default_features: true,
                features: vec!["named".to_owned()],
                ..FeatureArgs::default()
            }),
            [physical(&named_dep)]
        );
        assert_eq!(
            roots(FeatureArgs {
                all_features: true,
                ..FeatureArgs::default()
            }),
            [physical(&default_dep), physical(&named_dep)]
        );
    }

    #[test]
    fn a_registry_build_script_makes_the_snapshot_uncacheable() {
        let (_directory, root) = registry_workspace(true);
        let mut command = MetadataCommand::new();
        let _builder = command.current_dir(&root);
        let metadata = command.exec().expect("workspace metadata");
        let blake3 = metadata
            .packages
            .iter()
            .find(|package| package.name == "blake3")
            .expect("the workspace resolves blake3");

        assert!(blake3.source.is_some(), "blake3 must be a registry package");
        assert!(
            blake3.targets.iter().any(|target| target.kind.contains(&TargetKind::CustomBuild)),
            "blake3 must expose its build script in metadata"
        );

        let workspace = Utf8Path::new(metadata.workspace_root.as_str());
        let inputs = external_path_inputs(workspace, &FeatureArgs::default(), workspace).expect("metadata");

        assert!(
            inputs.has_build_scripts,
            "a registry build script can read uncaptured inputs, so its snapshot must be incomplete"
        );
    }

    #[test]
    fn discovery_refuses_inline_and_file_cargo_configuration_before_metadata() {
        let (_directory, root) = workspace();
        let args = SelectArgs {
            dir: root,
            ..SelectArgs::default()
        };

        for extra in [
            vec!["--config".to_owned(), "build.target = \"wasm32-wasip1\"".to_owned()],
            vec!["--config=outside.toml".to_owned()],
        ] {
            let failure = Survey::for_build(
                &args,
                None,
                &CargoOptions {
                    extra,
                    ..CargoOptions::default()
                },
            )
            .expect_err("unmodelled Cargo configuration must stop discovery");

            assert!(failure.is_usage(), "{failure}");
            assert!(failure.to_string().contains("--config"), "{failure}");
        }
    }

    #[test]
    fn discovery_propagates_a_configuration_failure() {
        let (_directory, root) = workspace();
        let config = root.join("gamma.toml");

        fs::create_dir_all(config.parent().expect("configuration parent")).expect("configuration parent");
        fs::write(&config, "cargo-args = [\n").expect("malformed configuration");
        let failure = Survey::new(
            &SelectArgs {
                dir: root,
                ..SelectArgs::default()
            },
            None,
        )
        .expect_err("configuration failure must not become default discovery settings");

        assert!(failure.is_usage(), "{failure}");
        assert!(failure.to_string().contains("gamma.toml"), "{failure}");
    }

    #[test]
    fn a_narrow_survey_keeps_unselected_dependency_roots() {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(&root, "Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"3\"\n");
        write(
            &root,
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nb = { path = \"../b\" }\n",
        );
        write(&root, "a/src/lib.rs", "pub fn a() -> bool { b::b() }\n");
        write(
            &root,
            "b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write(&root, "b/src/lib.rs", "pub fn b() -> bool { true }\n");

        let survey = Survey::for_build(
            &SelectArgs {
                dir: root,
                packages: vec!["a".to_owned()],
                ..SelectArgs::default()
            },
            None,
            &CargoOptions::default(),
        )
        .expect("the narrowed workspace should survey");

        assert_eq!(survey.selected, ["a"]);
        assert_eq!(survey.specs.get("a").map(|(path, _version)| path.as_str()), Some("a"));
        assert_eq!(survey.specs.get("b").map(|(path, _version)| path.as_str()), Some("b"));
    }

    #[test]
    fn a_package_that_depends_through_a_non_member_reaches_the_whole_workspace() {
        // Regression, issue-006. `cargo metadata --no-deps` does not list packages outside the
        // workspace, so an `app -> facade -> core` chain through a path dependency that is not a
        // member is invisible. Concluding "app does not reach core" from a graph with a hole in it
        // means never running app's tests against a mutant in core, and scoring that mutant
        // uncovered when a test does in fact cover it. Reaching everything is the fail-open answer.
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"app\"]\nexclude = [\"facade\"]\nresolver = \"3\"\n",
        );
        write(
            &root,
            "core/Cargo.toml",
            "[package]\nname = \"core\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(&root, "core/src/lib.rs", "pub fn add(a: i32, b: i32) -> i32 { a + b }\n");

        // Outside the workspace on purpose: this is the package the metadata cannot see through.
        write(
            &root,
            "facade/Cargo.toml",
            "[package]\nname = \"facade\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\ncore = { path = \"../core\" }\n\n[workspace]\n",
        );
        write(&root, "facade/src/lib.rs", "pub use core::add;\n");

        write(
            &root,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nfacade = { path = \"../facade\" }\n",
        );
        write(&root, "app/src/lib.rs", "pub fn go() -> i32 { facade::add(1, 2) }\n");

        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");
        let reach = reachable(&metadata);
        let from_app = reach.get("app").expect("app is a workspace member");

        assert!(from_app.contains("core"), "{from_app:?}");

        // The package with no such dependency keeps its exact reach: fail-open must not become
        // "everything reaches everything", which would run every binary for every mutant.
        let from_core = reach.get("core").expect("core is a workspace member");

        assert!(!from_core.contains("app"), "{from_core:?}");
    }

    /// `stages()` orders packages by the size of their reach sets, which is a topological order
    /// only because a dependency's reach set is a subset of its dependent's. An opaque package
    /// reaching every member breaks that on its own: a dependent that cannot reach some third
    /// member has the *smaller* set and sorts ahead of the package it depends on. So the union
    /// travels to the dependents too, and the sort keeps its premise.
    #[test]
    fn a_dependent_of_an_opaque_package_is_never_ordered_before_it() {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"opaque\", \"dependent\", \"unrelated\"]\nexclude = [\"outside\"]\nresolver = \"3\"\n",
        );

        // Outside the workspace, so the metadata cannot see through it and `opaque` reaches
        // everything rather than risk missing a path back into the workspace.
        write(
            &root,
            "outside/Cargo.toml",
            "[package]\nname = \"outside\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
        );
        write(&root, "outside/src/lib.rs", "pub fn f() {}\n");

        write(
            &root,
            "opaque/Cargo.toml",
            "[package]\nname = \"opaque\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\noutside = { path = \"../outside\" }\n",
        );
        write(&root, "opaque/src/lib.rs", "pub fn f() {}\n");

        write(
            &root,
            "dependent/Cargo.toml",
            "[package]\nname = \"dependent\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nopaque = { path = \"../opaque\" }\n",
        );
        write(&root, "dependent/src/lib.rs", "pub fn f() {}\n");

        write(
            &root,
            "unrelated/Cargo.toml",
            "[package]\nname = \"unrelated\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(&root, "unrelated/src/lib.rs", "pub fn f() {}\n");

        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");
        let reach = reachable(&metadata);
        let of = |name: &str| reach.get(name).cloned().unwrap_or_default();

        assert!(of("dependent").is_superset(&of("opaque")), "{reach:?}");

        let packages = vec!["opaque".to_owned(), "dependent".to_owned(), "unrelated".to_owned()];
        let stages = crate::discover::stages(&packages, &reach);
        let place = |name: &str| {
            stages
                .iter()
                .position(|stage| stage.iter().any(|member| member == name))
                .expect("every package is placed somewhere")
        };

        assert!(place("opaque") <= place("dependent"), "{stages:?}");
    }

    /// Cargo acts on the package that owns the directory it was invoked from, and mutation testing
    /// has far more reason to follow that rule than `cargo build` does: an unasked-for member costs
    /// a full build and test suite per mutant.
    #[test]
    fn a_run_from_inside_a_member_selects_that_member_alone() {
        let home = TempDir::new().expect("could not create a temporary directory");
        let root = Utf8Path::from_path(home.path()).expect("the temporary path is not UTF-8");

        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n",
        );
        write(
            root,
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "alpha/src/lib.rs", "pub fn a() {}\n");
        write(
            root,
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "beta/src/lib.rs", "pub fn b() {}\n");

        let metadata = load_metadata(root, &FeatureArgs::default()).expect("metadata");

        let inside = SelectArgs {
            dir: root.join("alpha"),
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &inside), once("alpha".to_owned()).collect());

        // A subdirectory of a member is still that member, which is where anyone actually stands.
        let deeper = SelectArgs {
            dir: root.join("alpha/src"),
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &deeper), once("alpha".to_owned()).collect());
    }

    /// `--workspace` is what widens the run, and `--package` still names the selection outright.
    #[test]
    fn the_whole_workspace_is_selected_only_when_asked_for() {
        let home = TempDir::new().expect("could not create a temporary directory");
        let root = Utf8Path::from_path(home.path()).expect("the temporary path is not UTF-8");

        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n",
        );
        write(
            root,
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "alpha/src/lib.rs", "pub fn a() {}\n");
        write(
            root,
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "beta/src/lib.rs", "pub fn b() {}\n");

        let metadata = load_metadata(root, &FeatureArgs::default()).expect("metadata");
        let both: HashSet<String> = ["alpha".to_owned(), "beta".to_owned()].into_iter().collect();

        let whole = SelectArgs {
            dir: root.join("alpha"),
            workspace: true,
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &whole), both);

        let named = SelectArgs {
            dir: root.join("alpha"),
            packages: vec!["beta".to_owned()],
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &named), once("beta".to_owned()).collect());

        // At the root of a virtual manifest no package owns the directory, and with no
        // `default-members` declared cargo means all of them.
        let outside = SelectArgs {
            dir: root.to_owned(),
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &outside), both);
    }

    /// At the workspace root the default members decide, exactly as they do for a bare `cargo test`.
    #[test]
    fn the_workspace_root_honours_the_default_members() {
        let home = TempDir::new().expect("could not create a temporary directory");
        let root = Utf8Path::from_path(home.path()).expect("the temporary path is not UTF-8");

        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\ndefault-members = [\"alpha\"]\nresolver = \"2\"\n",
        );
        write(
            root,
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "alpha/src/lib.rs", "pub fn a() {}\n");
        write(
            root,
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "beta/src/lib.rs", "pub fn b() {}\n");

        let metadata = load_metadata(root, &FeatureArgs::default()).expect("metadata");

        let at_root = SelectArgs {
            dir: root.to_owned(),
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &at_root), once("alpha".to_owned()).collect());
    }

    /// The sibling of the test above, with a root that is itself a package. Cargo's own
    /// `default_members` answers `["alpha"]` here too, but an `owning_package` lookup consulted
    /// first finds the root package and preempts it — so a bare `cargo gamma` mutates only the
    /// root while a bare `cargo test` runs `alpha`.
    #[test]
    fn a_root_package_workspace_honours_the_default_members() {
        let home = TempDir::new().expect("could not create a temporary directory");
        let root = Utf8Path::from_path(home.path()).expect("the temporary path is not UTF-8");

        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"host\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [workspace]\nmembers = [\"alpha\"]\ndefault-members = [\"alpha\"]\nresolver = \"2\"\n",
        );
        write(root, "src/lib.rs", "pub fn h() {}\n");
        write(
            root,
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        );
        write(root, "alpha/src/lib.rs", "pub fn a() {}\n");

        let metadata = load_metadata(root, &FeatureArgs::default()).expect("metadata");

        let at_root = SelectArgs {
            dir: root.to_owned(),
            ..SelectArgs::default()
        };

        assert_eq!(selected_packages(&metadata, &at_root), once("alpha".to_owned()).collect());
    }

    /// Cargo accepts a member outside the workspace root. `TargetFile::path` is documented as
    /// relative, and the filesystem layer's containment rests on that: `Utf8Path::join` with an
    /// absolute argument *replaces* the base, so an absolute path here sends every instrumented
    /// write into the user's real source tree instead of the scratch copy.
    #[test]
    fn a_member_outside_the_workspace_root_is_refused_rather_than_given_an_absolute_path() {
        let home = TempDir::new().expect("could not create a temporary directory");
        let base = Utf8Path::from_path(home.path()).expect("the temporary path is not UTF-8");
        let root = base.join("w");

        write(&root, "Cargo.toml", "[workspace]\nmembers = [\"../sibling\"]\nresolver = \"2\"\n");
        write(
            base,
            "sibling/Cargo.toml",
            "[package]\nname = \"sibling\"\nversion = \"0.0.0\"\nedition = \"2024\"\nworkspace = \"../w\"\n",
        );
        write(base, "sibling/src/lib.rs", "pub fn s() -> i32 { 1 + 2 }\n");

        let args = SelectArgs {
            dir: root,
            ..SelectArgs::default()
        };

        let failure = Survey::new(&args, None).expect_err("a member outside the root must be refused");

        assert!(failure.to_string().contains("outside the workspace root"), "{failure}");
    }

    #[test]
    fn a_registry_dependency_does_not_make_a_package_opaque() {
        // Regression, issue-006. Only a *path* dependency can lead back into the workspace. Marking
        // a package opaque for an ordinary crates.io dependency would make almost every real
        // workspace reach everything, undoing the scoping this whole graph exists for.
        let (_directory, root) = registry_workspace(false);
        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");
        let reach = reachable(&metadata);
        let from_library = reach.get("cargo-gamma-lib").expect("the library is a workspace member");

        assert!(
            !from_library.contains("cargo-gamma"),
            "this crate has many registry dependencies: {from_library:?}"
        );
    }

    /// A mutant whose package never had a file walked for it — because the mutant's own package
    /// name is wrong, or the two lists have simply drifted apart — must not silently inflate
    /// another package's counts. If it landed anywhere, the per-package report would blame the
    /// wrong crate for a mutant it never produced.
    #[test]
    fn a_mutant_from_a_package_no_file_was_walked_for_does_not_inflate_anothers_count() {
        let files = [TargetFile {
            path: Utf8PathBuf::from("core/src/lib.rs"),
            absolute: Utf8PathBuf::from("/tree/core/src/lib.rs"),
            package: "core".to_owned(),
            source: None,
        }];
        let mutants = [counting_mutant("core"), counting_mutant("ghost")];

        let mut lines = Vec::new();
        report_by_package(&files, &mutants, &mut |line: &str| lines.push(line.to_owned()));

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("core, 1 mutant in 1"), "{lines:?}");
    }

    #[test]
    fn planning_announces_the_scan_and_packages_and_starts_ordinals_at_one() {
        let (_directory, root) = workspace();
        let survey = survey(&root, SelectArgs::default());
        let file_count = survey.files.len();
        let mut messages = Vec::new();
        let plan = plan_survey(survey, &Selection::parse("arith.add_to_sub").expect("selection"), &mut |message| {
            messages.push(message.to_owned());
        })
        .expect("the fixture plans");

        assert_eq!(
            messages.first().map(String::as_str),
            Some(format!("{} for mutants", crate::report::quantity(file_count, "file")).as_str())
        );
        assert!(messages.iter().any(|message| message.starts_with("app, ")), "{messages:?}");
        assert!(messages.iter().any(|message| message.starts_with("core, ")), "{messages:?}");
        assert!(!plan.mutants.is_empty(), "the fixture yielded no mutants");
        assert_eq!(plan.mutants.iter().map(|mutant| mutant.ordinal).min(), Some(1));
    }

    ///
    /// `core` is a plain library, `app` is a binary that depends on it and also carries an example
    /// and an integration test — which is what makes it useful here, since those are exactly the
    /// target kinds the survey has to walk past.
    fn workspace() -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"app\"]\nresolver = \"3\"\n",
        );

        write(
            &root,
            "core/Cargo.toml",
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
        );
        write(&root, "core/src/lib.rs", "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n");
        write(&root, "core/src/generated.rs", "pub fn scale(x: i32) -> i32 {\n    x * 2\n}\n");

        write(
            &root,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore = { path = \"../core\" }\n",
        );
        write(&root, "app/src/main.rs", "fn main() {\n    let _ = 1 + 1;\n}\n");
        write(&root, "app/examples/demo.rs", "fn main() {\n    let _ = 2 + 2;\n}\n");
        write(&root, "app/tests/it.rs", "#[test]\nfn works() {\n    assert_eq!(1 + 1, 2);\n}\n");

        (directory, root)
    }

    /// Scanning package by package must reach exactly the population one whole-workspace scan does.
    ///
    /// The per-package selection is an index rather than a filter, because a filter walks every
    /// file in the workspace once per package. An index can disagree with the list it indexes in
    /// two ways a filter cannot — by missing a file, and by ordering them differently — and the
    /// second is the silent one, because path order is what makes the population deterministic.
    #[test]
    fn scanning_a_package_at_a_time_reaches_the_same_population_as_scanning_the_workspace() {
        let (_directory, root) = wide_workspace();
        let survey = survey(&root, SelectArgs::default());
        let selection = Selection::parse("all").expect("every mutator resolves");

        let mut ordinals = 0;
        let whole = survey.scan(None, &selection, &mut ordinals).expect("the fixture must scan");

        let mut ordinals = 0;
        let mut piecemeal: Vec<MutantId> = Vec::new();

        for package in survey.packages() {
            let scanned = survey
                .scan(Some(&package), &selection, &mut ordinals)
                .expect("the fixture must scan");

            piecemeal.extend(scanned.mutants.iter().map(|mutant| mutant.id.clone()));
        }

        let mut expected: Vec<MutantId> = whole.mutants.iter().map(|mutant| mutant.id.clone()).collect();
        let mut found = piecemeal.clone();

        expected.sort();
        found.sort();

        assert_eq!(found, expected, "package-by-package scanning reached a different population");

        // A package the workspace does not have is empty rather than the whole workspace, which is
        // what a lookup gets wrong if it falls back to the unfiltered list.
        let mut ordinals = 0;
        let absent = survey
            .scan(Some("nothing-by-this-name"), &selection, &mut ordinals)
            .expect("scanning nothing is not an error");

        assert!(absent.mutants.is_empty(), "{:?}", absent.mutants);
    }

    #[test]
    fn a_scan_interns_package_names_across_source_files() {
        let (_directory, root) = wide_workspace();
        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("all").expect("selection"), &mut ordinals)
            .expect("scan");
        let core: Vec<&Mutant> = scanned.mutants.iter().filter(|mutant| &*mutant.package == "core").collect();

        assert!(core.len() > 1, "the fixture needs mutants from several core files");
        let shared = &core[0].package;
        assert!(
            core.iter().all(|mutant| std::sync::Arc::ptr_eq(shared, &mutant.package)),
            "equal package names were not interned across files"
        );
    }

    #[test]
    fn into_plan_absorbs_nonzero_counts_and_restores_mutant_order() {
        let (_directory, root) = workspace();
        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let mut scanned = survey
            .scan(None, &Selection::parse("all").expect("selection"), &mut ordinals)
            .expect("scan");

        assert!(scanned.mutants.len() > 1, "the fixture needs enough mutants to reorder");
        scanned.mutants.reverse();
        scanned.suppressed = 2;
        scanned.sharded_out = 3;
        scanned.settled_out = 4;

        let plan = survey.into_plan(scanned);

        assert_eq!(plan.suppressed, 2);
        assert_eq!(plan.sharded_out, 3);
        assert_eq!(plan.settled_out, 4);
        assert!(
            plan.mutants.windows(2).all(|pair| {
                let left = &pair[0];
                let right = &pair[1];
                (left.file.as_ref(), left.span.start, left.mutator.as_ref())
                    <= (right.file.as_ref(), right.span.start, right.mutator.as_ref())
            }),
            "the plan did not restore source order"
        );
    }

    #[test]
    fn sharding_counts_every_live_mutant_it_withholds() {
        let (_directory, root) = workspace();
        let mut survey = survey(&root, SelectArgs::default());
        let selection = Selection::parse("all").expect("selection");
        let mut ordinals = 0;
        let whole = survey.scan(None, &selection, &mut ordinals).expect("scan");
        let live: Vec<&Mutant> = whole.mutants.iter().filter(|mutant| mutant.outcome == Outcome::Pending).collect();
        let (count, index, kept) = (2..=16)
            .flat_map(|count| (0..count).map(move |index| (count, index)))
            .find_map(|(count, index)| {
                let count = NonZeroU32::new(count).expect("the candidate range starts at two");
                let kept = live.iter().filter(|mutant| shard_of(&mutant.id, count) == index).count();
                (kept > 0 && kept < live.len()).then_some((count.get(), index, kept))
            })
            .expect("the fixture must split across some small shard count");

        survey.shard = Survey::shard_slots(&SelectArgs::default(), Some((count, index))).unwrap();
        let mut ordinals = 0;
        let shard = survey.scan(None, &selection, &mut ordinals).expect("sharded scan");

        assert_eq!(
            shard.mutants.iter().filter(|mutant| mutant.outcome == Outcome::Pending).count(),
            kept
        );
        assert_eq!(shard.sharded_out, live.len() - kept);
        assert_eq!(usize::try_from(ordinals).expect("ordinal count"), kept);
    }

    #[test]
    fn every_mutant_exclusion_rule_must_match() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "trait Diagnostic { fn value(&self) -> i32; }\n\
             struct Message;\n\
             impl Diagnostic for Message { fn value(&self) -> i32 { 1 + 2 } }\n",
        );

        let failure = Survey::new(
            &SelectArgs {
                dir: root,
                exclude_trait_impls: vec!["Diagnostic".to_owned(), "Diagnostc".to_owned()],
                ..SelectArgs::default()
            },
            None,
        )
        .expect_err("one unmatched entry must refuse the selection");

        assert!(failure.is_usage());
        assert!(failure.to_string().contains("entry 2"), "{failure}");
        assert!(failure.to_string().contains("Diagnostc"), "{failure}");
        assert!(failure.to_string().contains("matched no trait implementations"), "{failure}");
    }

    #[test]
    fn exclusion_validation_matches_implementations_without_selected_mutants() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "trait Diagnostic { fn write(&self); }\n\
             struct Message;\n\
             impl Diagnostic for Message { fn write(&self) {} }\n\
             pub fn compare(left: i32, right: i32) -> bool { left < right }\n",
        );

        let survey = survey(
            &root,
            SelectArgs {
                exclude_trait_impls: vec!["Diagnostic".to_owned()],
                ..SelectArgs::default()
            },
        );
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("relational").expect("selection"), &mut ordinals)
            .expect("the implementation exists even though it contains no selected mutant");

        assert!(!scanned.mutants.is_empty(), "the ordinary relational mutant remains selected");
    }

    #[test]
    fn package_scans_apply_exclusions_after_workspace_validation() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "trait Diagnostic { fn value(&self) -> i32; }\n\
             struct Message;\n\
             impl Diagnostic for Message { fn value(&self) -> i32 { 1 + 2 } }\n",
        );

        let survey = survey(
            &root,
            SelectArgs {
                exclude_trait_impls: vec!["Diagnostic".to_owned()],
                ..SelectArgs::default()
            },
        );
        let packages = survey.packages();

        assert_eq!(packages, ["app", "core"], "the non-matching package must be scanned first");

        let selection = Selection::parse("arith.add_to_sub").expect("selection");
        let mut ordinals = 0;
        let first = survey
            .scan(Some(&packages[0]), &selection, &mut ordinals)
            .expect("workspace validation already established the name");
        let second = survey
            .scan(Some(&packages[1]), &selection, &mut ordinals)
            .expect("the matching package is scanned normally");

        assert!(!first.mutants.is_empty(), "the first package still contributes ordinary mutants");
        let excluded: Vec<_> = second
            .mutants
            .iter()
            .filter(|mutant| {
                mutant.suppression.as_ref().is_some_and(|suppression| {
                    suppression.channel == Channel::Config
                        && suppression
                            .reason
                            .as_deref()
                            .is_some_and(|reason| reason.contains("trait implementation `Diagnostic`"))
                })
            })
            .collect();

        assert!(!excluded.is_empty(), "the excluded implementation remains visible");
        assert!(excluded.iter().all(|mutant| mutant.outcome == Outcome::Ignored));
        assert!(excluded.iter().all(|mutant| {
            mutant
                .suppression
                .as_ref()
                .is_some_and(|suppression| suppression.channel == Channel::Config)
        }));
        assert_eq!(second.suppressed, excluded.len());
    }

    #[test]
    fn exclusion_validation_is_independent_of_package_selection() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "struct Message;\n\
             impl core::fmt::Debug for Message {\n\
                 fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {\n\
                     formatter.write_str(\"message\")\n\
                 }\n\
             }\n",
        );

        let survey = Survey::new(
            &SelectArgs {
                dir: root,
                packages: vec!["app".to_owned()],
                exclude_trait_impls: vec!["Debug".to_owned()],
                ..SelectArgs::default()
            },
            None,
        )
        .expect("a workspace-wide exclusion may match outside the selected package");

        assert_eq!(survey.packages(), ["app"]);
    }

    /// A workspace whose shapes exercise the deduplication and graph-walking paths.
    ///
    /// `core` has both a library and a binary rooted in the same directory, so its files are
    /// walked twice; `mid` and `app` both depend on `core`, so the reachability walk meets it
    /// twice; and `core` reaches a module only through `#[cfg(test)]`.
    fn wide_workspace() -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"mid\", \"app\"]\nresolver = \"3\"\n",
        );

        write(
            &root,
            "core/Cargo.toml",
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"core-cli\"\npath = \"src/main.rs\"\n",
        );
        write(
            &root,
            "core/src/lib.rs",
            "#[cfg(test)]\nmod helpers;\n\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        );
        write(&root, "core/src/main.rs", "fn main() {\n    let _ = 1 + 1;\n}\n");
        write(&root, "core/src/helpers.rs", "pub fn double(x: i32) -> i32 {\n    x * 2\n}\n");

        write(
            &root,
            "mid/Cargo.toml",
            "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore = { path = \"../core\" }\n",
        );
        write(&root, "mid/src/lib.rs", "pub fn triple(x: i32) -> i32 {\n    x * 3\n}\n");

        write(
            &root,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore = { path = \"../core\" }\nmid = { path = \"../mid\" }\n",
        );
        write(&root, "app/src/main.rs", "fn main() {\n    let _ = 2 + 2;\n}\n");

        (directory, root)
    }

    /// A workspace wide enough that the scan's parallelism and its collision handling both matter.
    ///
    /// The filler files are byte-identical on purpose. Identical text in different files is what
    /// exercises the duplicate screen, whose winner depends on visit order, and thirty-two of them
    /// is enough that the workers finish in a different order from one run to the next.
    fn repeatable_workspace() -> (TempDir, Utf8PathBuf) {
        let (directory, root) = wide_workspace();

        for at in 0..32 {
            write(
                &root,
                &format!("core/src/filler{at}.rs"),
                "pub fn value(x: i32) -> i32 {\n    x + 1\n}\n",
            );
        }

        // One suppressed site, so that the withheld set is part of what is being compared rather
        // than being uniformly empty.
        write(
            &root,
            "mid/src/quiet.rs",
            "#[gamma::skip(reason = \"the population has to be stable including what was withheld\")]\npub fn quiet(x: i32) -> i32 {\n    x - 1\n}\n",
        );

        (directory, root)
    }

    /// Everything about a mutant that two runs over an unchanged tree have to agree on.
    fn fingerprint(mutant: &Mutant) -> String {
        format!(
            "{}|{}|{}|{}|{:?}|{}|{}|{}|{}|{:?}|{:?}|{:?}",
            mutant.ordinal,
            mutant.id,
            mutant.file,
            mutant.package,
            mutant.span,
            mutant.line,
            mutant.column,
            mutant.mutator,
            mutant.item_path,
            mutant.shape,
            mutant.outcome,
            mutant.replacement,
        )
    }

    /// Two scans of an unchanged tree produce the same population, in the same order.
    ///
    /// Ordering is stabilized within a file and identifiers are stable for identical input, but
    /// neither of those covers the two places order is decided across files: the per-worker partial
    /// results are merged in completion order, and the duplicate screen resolves a collision in
    /// favour of whichever site it visited first. Both are load-bearing — ordinals are assigned
    /// from the merged order, and `--iterate`, sharding and every run-to-run comparison the tool
    /// invites are built on the population being the same population.
    ///
    /// The whole plan is compared, not just the identifiers: an ordinal, a span or a replacement
    /// that moved would leave the identifier set intact and still make two reports incomparable.
    ///
    /// Three scans rather than two, because a merge that depends on completion order does not
    /// necessarily disagree on the first attempt.
    #[test]
    fn scanning_an_unchanged_tree_twice_produces_the_same_population() {
        let (_directory, root) = repeatable_workspace();
        let selection = Selection::parse("all").expect("every mutator resolves");

        let mut populations = Vec::new();
        let mut counts = Vec::new();

        for _ in 0..3 {
            let survey = survey(&root, SelectArgs::default());
            let mut ordinals = 0;
            let scanned = survey.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
            let plan = survey.into_plan(scanned);

            counts.push((
                plan.files.iter().map(|file| file.path.to_string()).collect::<Vec<_>>(),
                plan.suppressed,
                plan.sharded_out,
                plan.settled_out,
            ));
            populations.push(plan.mutants.iter().map(fingerprint).collect::<Vec<_>>());
        }

        assert!(
            !populations[0].is_empty(),
            "the fixture produced no mutants, so this proves nothing"
        );
        assert!(counts[0].1 > 0, "the fixture suppressed nothing, so the withheld set is untested");

        assert_eq!(populations[1], populations[0], "the second scan found a different population");
        assert_eq!(populations[2], populations[0], "the third scan found a different population");
        assert_eq!(counts[1], counts[0], "the second scan disagreed about the files or the counts");
        assert_eq!(counts[2], counts[0], "the third scan disagreed about the files or the counts");
    }

    /// A workspace wide enough to keep several survey workers busy, with one file that kills the
    /// worker unlucky enough to claim it.
    fn probe_workspace() -> (TempDir, Utf8PathBuf) {
        let (directory, root) = wide_workspace();

        for at in 0..64 {
            write(
                &root,
                &format!("core/src/filler{at}.rs"),
                "pub fn value(x: i32) -> i32 {\n    x + 1\n}\n",
            );
        }

        write(&root, &format!("core/src/{PANIC_PROBE}"), "pub fn nothing() {}\n");

        (directory, root)
    }

    /// A worker that dies while parsing still has two barrier waits ahead of it, and every other
    /// worker is blocked on them. If it unwinds straight past, they wait forever, `thread::scope`
    /// waits on them, and the panic is never re-raised — the run hangs with no diagnosis.
    ///
    /// Run under the shared watchdog, because the failure this guards against is a hang and an
    /// unbounded test would take the whole suite down with it rather than reporting.
    #[test]
    fn a_worker_that_panics_while_parsing_does_not_wedge_the_others_at_the_barrier() {
        let (directory, root) = probe_workspace();

        let panicked = crate::testing::within(crate::testing::WATCHDOG, "the scan", move || {
            catch_unwind(AssertUnwindSafe(|| {
                let survey = survey(&root, SelectArgs::default());
                let mut ordinals = 0;

                survey
                    .scan(None, &Selection::parse("@all").expect("selection"), &mut ordinals)
                    .map(|scanned| scanned.mutants.len())
            }))
            .is_err()
        });

        assert!(panicked, "the worker's panic must reach the caller, not be swallowed");

        // Kept alive until here rather than dropped at the top: the fixture tree has to outlive the
        // scan that reads it, and the watchdog's body owns everything it touches.
        drop(directory);
    }

    fn write(root: &Utf8Path, relative: &str, text: &str) {
        if matches!(relative, "Cargo.toml" | ".cargo/config" | ".cargo/config.toml") {
            crate::testing::write_project(root.as_std_path(), &[(relative, text)]);
        } else {
            crate::testing::write_fixture(root.as_std_path(), &[(relative, text)]);
        }
    }

    fn assert_offline_configuration(root: &Utf8Path) {
        let document: toml_edit::DocumentMut = fs::read_to_string(root.join(".cargo/config.toml"))
            .expect("the project fixture has a Cargo configuration")
            .parse()
            .expect("project fixtures contain valid Cargo configuration");
        assert_eq!(document["net"]["offline"].as_bool(), Some(true));
    }

    /// The walk is the sole producer of the candidate file list, and a walk error is per entry: a
    /// directory that cannot be read yields one error and then no descendants at all. Swallowing it
    /// takes that whole subtree out of the population and out of the denominator, and reports a
    /// better score for it.
    #[test]
    fn a_directory_that_cannot_be_walked_is_reported_rather_than_passed_off_as_empty() {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");
        let missing = root.join("vanished");
        let error = walk_rust_files(&missing).expect_err("a directory that is not there cannot have been walked");

        assert!(error.to_string().contains("vanished"), "{error}");

        // The same walk over a directory that is really there still lists what it holds.
        write(&root, "here/z.rs", "pub fn z() {}\n");
        write(&root, "here/a.rs", "pub fn a() {}\n");
        write(&root, "here/notes.txt", "not a source file\n");

        let listed = walk_rust_files(&root.join("here")).expect("a readable directory walks");

        assert_eq!(listed, vec![root.join("here/a.rs"), root.join("here/z.rs")]);
    }

    /// A source file whose path cannot be spelled as UTF-8 is one this run would have mutated and
    /// now cannot name, so it is refused rather than quietly left out of the population. A file of
    /// any other kind was never in the population and its spelling decides nothing.
    #[cfg(unix)]
    #[test]
    fn a_source_file_with_a_path_that_is_not_utf8_is_reported_rather_than_dropped() {
        use std::os::unix::ffi::OsStrExt;

        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(&root, "src/lib.rs", "pub fn f() {}\n");

        let odd = directory.path().join("src").join(OsStr::from_bytes(b"lat\xffin.rs"));

        fs::write(&odd, "pub fn g() {}\n").expect("the fixture file is written");

        let error = walk_rust_files(&root.join("src")).expect_err("a source file nobody can name is not skipped");

        assert!(error.to_string().contains("not UTF-8"), "{error}");

        // Renamed to something that is not a source file, it is out of the population anyway.
        fs::rename(&odd, directory.path().join("src").join(OsStr::from_bytes(b"lat\xffin.txt"))).expect("renamed");

        let listed = walk_rust_files(&root.join("src")).expect("a file that is not Rust says nothing about the walk");

        assert_eq!(listed, vec![root.join("src/lib.rs")]);
    }

    fn survey(root: &Utf8Path, args: SelectArgs) -> Survey {
        Survey::new(
            &SelectArgs {
                dir: root.to_owned(),
                ..args
            },
            None,
        )
        .expect("the fixture workspace must survey")
    }

    #[test]
    fn package_selection_uses_owned_resolution_and_handles_legacy_metadata() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/correctness/resource-dependencies.json")).unwrap();
        for legacy in [false, true] {
            let mut value = fixture.clone();
            if legacy {
                let _removed = value.as_object_mut().unwrap().remove("workspace_default_members");
            }
            let metadata: Metadata = from_value(value).unwrap();
            for (dir, expected) in [
                (metadata.packages[1].manifest_path.parent().unwrap().join("src"), vec!["beta"]),
                (
                    Utf8PathBuf::from("unowned"),
                    if legacy { vec!["alpha", "beta"] } else { vec!["alpha"] },
                ),
                (
                    metadata.workspace_root.clone(),
                    if legacy { vec!["alpha", "beta"] } else { vec!["alpha"] },
                ),
            ] {
                let args = SelectArgs {
                    dir,
                    ..SelectArgs::default()
                };
                assert_eq!(
                    selected_packages_with(&metadata, &args, Utf8Path::to_owned),
                    expected.into_iter().map(str::to_owned).collect()
                );
            }
        }
    }

    #[test]
    fn a_failed_configuration_probe_retains_both_sides_of_target_and_feature_predicates() {
        let build = crate::cfg::Build {
            target: Some("synthetic-target".into()),
            ..crate::cfg::Build::default()
        };
        let enabled = HashMap::from_iter([("alpha".to_owned(), vec!["enabled".to_owned()])]);
        let cfgs = configuration_with(&build, &enabled, |requested| {
            assert_eq!(requested, &build);
            Err(error!("configuration probe refused"))
        });
        let cfg = cfgs.for_package("alpha");
        for predicate in ["unix", "not(unix)", "feature = \"enabled\"", "not(feature = \"enabled\")"] {
            assert!(cfg.holds_str(predicate), "{predicate}");
        }
    }

    #[test]
    fn survey_retains_the_injected_cargo_target_directory() {
        let root = Utf8PathBuf::from("synthetic/workspace");
        let target = Utf8PathBuf::from("synthetic/distinct-metadata-target");
        let metadata: Metadata = from_value(json!({
            "packages": [],
            "workspace_members": [],
            "workspace_default_members": [],
            "resolve": null,
            "workspace_root": root,
            "target_directory": target,
            "build_directory": target,
            "metadata": {},
            "version": 1
        }))
        .expect("fixture metadata parses");
        let args = SelectArgs {
            dir: root,
            ..SelectArgs::default()
        };

        let survey = Survey::for_build_with_metadata(
            &args,
            None,
            None,
            &CargoOptions::default(),
            &FeatureArgs::default(),
            &metadata,
            ExternalPathInputs::default(),
            false,
            |_, _| Ok(()),
            |_root, _cargo, _enabled| Cfgs::default(),
            |_, _| panic!("empty metadata has no source directories"),
            validate_trait_exclusions,
            Diff::read,
        )
        .expect("the injected metadata must survey");

        assert_eq!(survey.target, target);
    }

    /// A malformed suppression directive is a mistake in the user's own source, and it has to stop
    /// the scan with the same named error `suppress::directives` itself would report, rather than
    /// being swallowed by the parallel scan and the mutant simply going unsuppressed with nothing
    /// to explain why: the directive is why the file was written, and a typo in it should not
    /// silently disable itself.
    #[test]
    fn an_unknown_suppression_directive_fails_the_scan_rather_than_being_ignored() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "#[gamma::note]\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        );

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;

        let error = survey
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect_err("the directive names no known intent");

        assert!(error.to_string().contains("unknown directive"), "{error}");
    }

    /// A file this tool cannot walk is left out and named, rather than taking the workspace with it.
    ///
    /// The nesting guard exists because a recursive descent over deep enough source runs out of
    /// stack, and `rustc` builds files far deeper than this tool can walk — a generated parser
    /// table or a macro-expanded literal is the ordinary case. So this is the one parse failure
    /// that says nothing about whether the workspace is sound, and refusing the run over it makes
    /// a valid workspace unmeasurable. The file is skipped, and the skip reaches the plan so that
    /// the score is read knowing which code is not in it: a file dropped in silence is
    /// indistinguishable from a file with nothing worth mutating.
    #[test]
    fn a_file_too_deep_to_walk_is_left_out_by_name_rather_than_stopping_the_scan() {
        let (_directory, root) = workspace();

        let deep = too_deep_source();

        write(&root, "core/src/deep.rs", &deep);
        write(
            &root,
            "core/src/lib.rs",
            "mod deep;\n\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        );

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;

        let scanned = survey
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect("a file this tool cannot walk does not make the workspace unmeasurable");

        assert_eq!(scanned.skipped.len(), 1, "{:?}", scanned.skipped);

        let note = scanned.skipped.first().expect("one file was skipped");

        assert!(note.contains("deep.rs"), "the skip does not name the file: {note}");
        assert!(note.contains("nests deeper"), "the skip does not say why: {note}");

        // The rest of the package is still measured, which is the whole point of skipping rather
        // than refusing.
        assert!(
            scanned.mutants.iter().any(|mutant| mutant.file.as_str().ends_with("lib.rs")),
            "{:?}",
            scanned.mutants.iter().map(|mutant| mutant.file.as_str()).collect::<Vec<_>>()
        );
        let skipped_path = Utf8Path::new("core/src/deep.rs");
        assert!(!scanned.digests.contains_key(skipped_path));
        assert!(!scanned.sources.contains_key(skipped_path));
        let plan = survey.into_plan(scanned);
        let skipped_file = plan
            .files
            .iter()
            .find(|file| file.path.as_path() == skipped_path)
            .expect("the source was selected");
        assert!(skipped_file.source.is_none());
        assert!(!plan.digests.contains_key(skipped_path));
        let info = crate::fixtures::report_with(None, 200, Vec::new()).config;
        let newer = crate::elements::build(&plan, crate::elements::Thresholds::default(), info).unwrap();
        assert!(newer.config.as_ref().unwrap().population_complete);
        assert!(!newer.files.contains_key(skipped_path.as_str()));
        assert!(newer.files.contains_key("core/src/lib.rs"));
        let mut old = crate::fixtures::report_with(None, 100, vec![crate::fixtures::mutant_result_at("last", 1, "Survived")]);
        let previous_file = old.files.remove("src/lib.rs").unwrap();
        let _previous = old.files.insert(skipped_path.to_string(), previous_file);
        let merged = crate::merge::merge(&[("old".into(), old), ("new".into(), newer)], 300, None);
        assert_eq!(merged.withdrawn, 0);
        let report = merged.report.unwrap();
        assert_eq!(report.files[skipped_path.as_str()].mutants[0].status, "Survived");
    }

    /// Source deliberately deeper than the parser accepts, without reading the implementation
    /// limit: these regressions exercise how a refused file is handled, not where refusal starts.
    fn too_deep_source() -> String {
        let depth = 512;

        format!("pub fn deep() -> i32 {{\n    {}1{}\n}}\n", "(".repeat(depth), ")".repeat(depth))
    }

    /// The same deeply nested file, reached only as a module declaration, must be skipped rather
    /// than fail the run.
    ///
    /// Narrowing `--files` moves a file out of the mutating population and into the
    /// declaration-only scan, which exists purely to learn which modules are test-only or
    /// inactive. If that scan propagated the nesting-limit error, the very same buildable
    /// workspace would measure partially under a wide selection and refuse to run at all under a
    /// narrow one — a selection flag deciding whether the tree is sound. Both selections must
    /// complete, and both must name the same file for the same reason.
    #[test]
    fn a_file_too_deep_to_walk_is_skipped_the_same_way_when_only_its_declarations_are_needed() {
        let (_directory, root) = workspace();

        let deep = too_deep_source();

        write(&root, "core/src/deep.rs", &deep);
        write(
            &root,
            "core/src/lib.rs",
            "mod deep;\n\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        );

        let scan_with = |args: SelectArgs| {
            let survey = survey(&root, args);
            let mut ordinals = 0;

            survey
                .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
                .expect("a file this tool cannot walk does not make the workspace unmeasurable")
        };

        let wide = scan_with(SelectArgs::default());

        // Narrow enough that `core/src/deep.rs` is no longer mutated, and so is read only for the
        // module declarations it might contain.
        let narrow = scan_with(SelectArgs {
            files: vec!["core/src/lib.rs".to_owned()],
            ..SelectArgs::default()
        });

        assert_eq!(narrow.skipped, wide.skipped, "the same file must be reported either way");
        assert_eq!(narrow.skipped.len(), 1, "{:?}", narrow.skipped);

        let note = narrow.skipped.first().expect("one file was skipped");

        assert!(note.contains("deep.rs"), "the skip does not name the file: {note}");
        assert!(note.contains("nests deeper"), "the skip does not say why: {note}");

        // And the narrowed selection still measures what it did select, rather than being emptied
        // by the file it could not read.
        assert!(
            narrow.mutants.iter().any(|mutant| mutant.file.as_str().ends_with("lib.rs")),
            "{:?}",
            narrow.mutants.iter().map(|mutant| mutant.file.as_str()).collect::<Vec<_>>()
        );
    }

    /// A stated value the tool cannot honour stops the scan for the same reason a misspelled
    /// suppression does: the author wrote it believing it was working. The compiler catches this
    /// too, but not until a mutant is built, and a run that quietly collected the site's guessed
    /// values in the meantime would report a mutation score computed from mutants the author had
    /// already said were the wrong question.
    #[test]
    fn a_stated_value_that_cannot_be_honoured_fails_the_scan_rather_than_being_ignored() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "#[gamma::value(1, 2)]\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        );

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;

        let error = survey
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect_err("two expressions are not one value");

        assert!(error.to_string().contains("states one value"), "{error}");
        assert!(error.to_string().contains("core/src/lib.rs:1"), "{error}");
    }

    /// A stated value that is well formed is collected rather than reported.
    ///
    /// The other half of the check: a rule that fires on correct source is worse than no rule,
    /// because the only way out of it is to stop using the feature.
    #[test]
    fn a_stated_value_reaches_the_population_as_a_mutant_of_its_own() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "#[gamma::value(a - b)]\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        );

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("fn_value").expect("every mutator resolves"), &mut ordinals)
            .expect("a well-formed stated value is not an error");

        let stated: Vec<&Mutant> = scanned
            .mutants
            .iter()
            .filter(|mutant| &*mutant.mutator == "fn_value.stated")
            .collect();

        assert_eq!(stated.len(), 1, "{:?}", scanned.mutants);
        assert_eq!(stated[0].replacement, "a - b");
    }

    #[test]
    fn a_qualified_cross_file_default_remains_eligible_without_path_resolved_evidence() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "mod model;\npub fn widget() -> model::Widget { model::Widget }\n",
        );
        write(&root, "core/src/model.rs", "#[derive(Default)]\npub struct Widget;\n");

        let survey = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("fn_value.default").expect("selection"), &mut ordinals)
            .expect("scan");

        assert_eq!(scanned.mutants.len(), 1, "{:?}", scanned.mutants);
        assert_eq!(scanned.mutants[0].replacement, "Default::default()");
    }

    #[test]
    fn a_qualified_cross_file_alias_does_not_borrow_root_type_evidence() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "pub struct Value;\nmod model;\npub fn value() -> model::Value { false }\n",
        );
        write(&root, "core/src/model.rs", "pub type Value = bool;\n");

        let survey = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("fn_value.default").expect("selection"), &mut ordinals)
            .expect("scan");

        assert!(scanned.mutants.is_empty(), "{:?}", scanned.mutants);
    }

    #[test]
    fn a_file_filter_preserves_local_generic_collection_eligibility() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "#[derive(Default)] struct Vec<T>(T);\npub fn values() -> Vec<u8> { Vec(7) }\n",
        );

        let survey = survey(
            &root,
            SelectArgs {
                files: vec!["core/src/lib.rs".to_owned()],
                ..SelectArgs::default()
            },
        );
        let mut ordinals = 0;
        let scanned = survey
            .scan(
                None,
                &Selection::parse("fn_value.empty_collection").expect("selection"),
                &mut ordinals,
            )
            .expect("scan");

        assert_eq!(scanned.mutants.len(), 1, "{:?}", scanned.mutants);
        assert_eq!(scanned.mutants[0].replacement, "Default::default()");
    }

    #[test]
    fn a_skipped_file_cannot_supply_a_positive_default_proof() {
        let (_directory, root) = workspace();
        let deep = format!(
            "impl Default for crate::Config {{ fn default() -> Self {{ crate::Config }} }}\n{}",
            too_deep_source()
        );

        write(&root, "core/src/deep.rs", &deep);
        write(
            &root,
            "core/src/lib.rs",
            "mod deep;\npub struct Config;\npub fn config() -> Config { Config }\n",
        );

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("fn_value.default").expect("selection"), &mut ordinals)
            .expect("scan");

        assert_eq!(scanned.skipped.len(), 1, "{:?}", scanned.skipped);
        assert!(scanned.mutants.is_empty(), "{:?}", scanned.mutants);
    }

    #[test]
    fn same_named_types_in_different_packages_keep_separate_default_evidence() {
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "pub struct Config;\npub fn config() -> Config { Config }\n",
        );
        write(
            &root,
            "app/src/main.rs",
            "#[derive(Default)] struct Config;\nfn config() -> Config { Config }\nfn main() {}\n",
        );

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("fn_value.default").expect("selection"), &mut ordinals)
            .expect("scan");

        let defaults: Vec<&Mutant> = scanned
            .mutants
            .iter()
            .filter(|mutant| mutant.mutator.as_ref() == "fn_value.default")
            .collect();

        assert_eq!(defaults.len(), 1, "{:?}", scanned.mutants);
        assert_eq!(&*defaults[0].package, "app");
    }

    /// A file walked once per target still appears once, and test-only modules never appear.
    #[test]
    fn files_reached_twice_are_listed_once_and_test_only_modules_are_dropped() {
        let (_directory, root) = wide_workspace();
        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("@all").expect("selection"), &mut ordinals)
            .expect("scan");
        let plan = survey.into_plan(scanned);

        let listed: Vec<&Utf8PathBuf> = plan.files.iter().map(|file| &file.path).collect();
        let core_lib = Utf8PathBuf::from("core/src/lib.rs");

        assert_eq!(listed.iter().filter(|path| ****path == core_lib).count(), 1, "{listed:?}");

        // `helpers.rs` is only ever reached through `#[cfg(test)] mod helpers;`, so it is test
        // code however ordinary it looks, and none of its mutants belong in the population.
        assert!(
            !plan.mutants.iter().any(|mutant| mutant.file.as_str().ends_with("helpers.rs")),
            "{:?}",
            plan.mutants.iter().map(|mutant| &mutant.file).collect::<Vec<_>>()
        );
    }

    /// A package two others depend on is visited once, however many paths lead to it.
    #[test]
    fn a_package_reached_by_two_paths_is_walked_once() {
        let (_directory, root) = wide_workspace();
        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("@all").expect("selection"), &mut ordinals)
            .expect("scan");
        let plan = survey.into_plan(scanned);

        // `app` reaches `core` directly and again through `mid`; the graph walk has to terminate
        // and report it once rather than loop or double-count.
        let reached = plan.reach.get("app").expect("app should have a reachable set");

        assert!(reached.contains("core"), "{reached:?}");
        assert!(reached.contains("mid"), "{reached:?}");
    }

    /// The names `--include-test` and `--exclude-test` are checked against.
    #[test]
    fn every_test_target_in_the_workspace_is_named() {
        let (_directory, root) = workspace();
        let survey = survey(&root, SelectArgs::default());

        // `it` is the integration target under `app/tests`, and the lib and bin targets are named
        // because their own unit tests build into binaries of the same name. `demo` is an example,
        // which cargo does not build as a test unless the manifest says so.
        assert!(survey.tests.contains(&"it".to_owned()), "{:?}", survey.tests);
        assert!(survey.tests.contains(&"core".to_owned()), "{:?}", survey.tests);
        assert!(survey.tests.contains(&"app".to_owned()), "{:?}", survey.tests);
        assert!(!survey.tests.contains(&"demo".to_owned()), "{:?}", survey.tests);

        assert_eq!(
            survey.library_tests,
            [LibraryTestTarget {
                package: "core".to_owned(),
                target: "core".to_owned(),
            }]
        );
    }

    #[test]
    fn test_target_names_are_sorted_and_deduplicated_across_packages() {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 path");

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"zeta\", \"alpha\"]\nresolver = \"3\"\n",
        );
        for package in ["zeta", "alpha"] {
            write(
                &root,
                &format!("{package}/Cargo.toml"),
                &format!("[package]\nname = \"{package}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n"),
            );
            write(&root, &format!("{package}/src/lib.rs"), "pub fn value() {}\n");
            write(&root, &format!("{package}/tests/shared.rs"), "#[test]\nfn shared() {}\n");
        }

        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");

        assert_eq!(test_targets(&metadata), ["alpha", "shared", "zeta"]);
        assert_eq!(
            library_tests(&metadata),
            [
                LibraryTestTarget {
                    package: "alpha".to_owned(),
                    target: "alpha".to_owned(),
                },
                LibraryTestTarget {
                    package: "zeta".to_owned(),
                    target: "zeta".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn a_library_with_tests_disabled_is_not_a_library_oracle() {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 path");

        write(
            &root,
            "Cargo.toml",
            "[package]\nname = \"disabled\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [lib]\ntest = false\n",
        );
        write(&root, "src/lib.rs", "pub fn value() {}\n");

        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");

        assert_eq!(library_tests(&metadata).len(), 0);
    }

    #[test]
    fn explicit_library_crate_types_remain_library_oracles() {
        for crate_types in ["[\"rlib\"]", "[\"dylib\"]", "[\"cdylib\", \"rlib\"]", "[\"staticlib\"]"] {
            let directory = TempDir::new().expect("a temporary directory");
            let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("UTF-8 path");
            write(
                &root,
                "Cargo.toml",
                &format!(
                    "[package]\nname = \"explicit\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
                     [lib]\ncrate-type = {crate_types}\n"
                ),
            );
            write(&root, "src/lib.rs", "pub fn value() {}\n");
            let metadata = load_metadata(&root, &FeatureArgs::default()).expect("metadata");

            assert_eq!(
                library_tests(&metadata),
                [LibraryTestTarget {
                    package: "explicit".to_owned(),
                    target: "explicit".to_owned(),
                }],
                "{crate_types}"
            );
        }
    }

    /// A proc macro's code runs inside `rustc` while another crate is compiled, but a run builds
    /// once and only then selects a mutant per test process. No mutant of one can therefore ever be
    /// killed, so mutating it would charge for the work and hand back guaranteed survivors. An
    /// ordinary library in the same workspace must still be mutated, or this would be a way to lose
    /// real coverage.
    #[test]
    fn a_proc_macro_target_yields_no_mutants_while_its_neighbours_still_do() {
        let (_directory, root) = workspace();

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"app\", \"macros\"]\nresolver = \"3\"\n",
        );
        write(
            &root,
            "macros/Cargo.toml",
            "[package]\nname = \"macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
        );
        write(&root, "macros/src/lib.rs", "pub fn widen(x: i32) -> i32 {\n    x + 1\n}\n");

        let survey = survey(&root, SelectArgs::default());
        assert!(
            survey
                .library_tests
                .iter()
                .any(|target| target.package == "macros" && target.target == "macros")
        );
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect("the fixture must scan");

        let mutated: HashSet<&str> = scanned.mutants.iter().map(|mutant| mutant.file.as_str()).collect();

        assert!(
            !mutated.iter().any(|file| file.contains("macros")),
            "a proc-macro target must not be mutated: {mutated:?}"
        );
        assert!(
            mutated.iter().any(|file| file.contains("core")),
            "ordinary libraries must still be mutated: {mutated:?}"
        );
    }

    /// Every mutant is reached through a call to the guard runtime, so mutating the runtime itself
    /// would put that call inside the crate that defines it and the tree would stop compiling. This
    /// only arises for a workspace that builds the runtime — this one, when it runs on itself — but
    /// the exclusion is keyed on the library's name, so a fixture declaring the same name proves it
    /// without needing the real crate. Its neighbours must still be mutated.
    #[test]
    fn the_guard_runtime_yields_no_mutants_while_its_neighbours_still_do() {
        let (_directory, root) = workspace();

        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"app\", \"rt\"]\nresolver = \"3\"\n",
        );
        write(
            &root,
            "rt/Cargo.toml",
            &format!(
                "[package]\nname = \"rt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"{}\"\n",
                crate::exec::RUNTIME_CRATE
            ),
        );
        write(&root, "rt/src/lib.rs", "pub fn widen(x: i32) -> i32 {\n    x + 1\n}\n");

        let survey = survey(&root, SelectArgs::default());
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect("the fixture must scan");

        let mutated: HashSet<&str> = scanned.mutants.iter().map(|mutant| mutant.file.as_str()).collect();

        assert!(
            !mutated.iter().any(|file| file.contains("rt")),
            "the guard runtime must not be mutated: {mutated:?}"
        );
        assert!(
            mutated.iter().any(|file| file.contains("core")),
            "ordinary libraries must still be mutated: {mutated:?}"
        );
    }

    /// Test targets are collected across the whole workspace, since `--package` says what to
    /// mutate while these patterns say what judges it.
    #[test]
    fn test_targets_are_named_even_for_packages_left_unmutated() {
        let (_directory, root) = workspace();
        let args = SelectArgs {
            dir: root,
            packages: vec!["core".to_owned()],
            ..SelectArgs::default()
        };
        let survey = Survey::new(&args, None).expect("survey");

        assert!(survey.tests.contains(&"it".to_owned()), "{:?}", survey.tests);
    }

    #[test]
    fn a_file_filter_still_recognizes_a_test_only_module_declared_outside_the_filter() {
        let (_directory, root) = workspace();
        write(
            &root,
            "core/src/lib.rs",
            "#[cfg(test)]\n#[path = \"reader_tests.rs\"]\nmod tests;\n",
        );
        write(
            &root,
            "core/src/reader_tests.rs",
            "#[test]\nfn reads() {\n    assert_eq!(1 + 2, 3);\n}\n",
        );

        let survey = survey(
            &root,
            SelectArgs {
                files: vec!["core/src/reader_tests.rs".to_owned()],
                ..SelectArgs::default()
            },
        );
        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("@all").expect("selection"), &mut ordinals)
            .expect("scan");

        assert!(scanned.mutants.is_empty(), "{:?}", scanned.mutants);
    }

    #[test]
    fn a_package_that_is_not_in_the_workspace_is_a_usage_error() {
        // Silently surveying nothing would report a perfect score for a package name that was
        // simply mistyped, which is the worst possible way to learn about a typo.
        let (_directory, root) = workspace();
        let args = SelectArgs {
            dir: root,
            packages: vec!["nosuch".to_owned()],
            ..SelectArgs::default()
        };

        let error = Survey::new(&args, None).expect_err("an unknown package must not survey");

        assert!(error.to_string().contains("nosuch"), "{error}");
        assert!(error.is_usage(), "{error}");
    }

    #[test]
    fn naming_one_package_leaves_the_others_alone() {
        let (_directory, root) = workspace();
        let plan = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );

        assert!(plan.files.iter().all(|file| file.package == "core"), "{:?}", plan.files);
        assert_eq!(
            plan.roots.keys().map(String::as_str).collect::<Vec<_>>(),
            ["core"],
            "only selected packages contribute module roots"
        );
        assert!(
            plan.roots
                .get("core")
                .is_some_and(|roots| roots.iter().any(|path| path.ends_with("core/src/lib.rs"))),
            "{:?}",
            plan.roots
        );
    }

    /// A workspace-wide exclusion must survive a run narrowed to one package.
    ///
    /// The patterns are written once, in `gamma.toml`, for the whole workspace, while `--package`
    /// narrows a single run. Checking them against only the narrowed files makes a correct config
    /// fail outright the moment someone runs a single package — which is what anyone iterating on
    /// one crate does, so the config that works in CI breaks on every local run.
    #[test]
    fn a_pattern_naming_another_package_is_still_matched_when_one_package_is_named() {
        let (_directory, root) = workspace();
        let args = SelectArgs {
            dir: root,
            packages: vec!["core".to_owned()],
            exclude_files: vec!["app/**".to_owned()],
            ..SelectArgs::default()
        };

        let plan = Survey::new(&args, None).expect("a pattern naming an unselected package must not be an error");

        assert!(plan.files.iter().all(|file| file.package == "core"), "{:?}", plan.files);
    }

    /// The wider walk must not weaken the check that catches a genuine typo.
    #[test]
    fn a_pattern_matching_nothing_in_the_whole_workspace_is_still_an_error() {
        let (_directory, root) = workspace();
        let args = SelectArgs {
            dir: root,
            packages: vec!["core".to_owned()],
            exclude_files: vec!["nosuch/**".to_owned()],
            ..SelectArgs::default()
        };

        let error = Survey::new(&args, None).expect_err("a pattern matching nothing must not survey");

        assert!(error.to_string().contains("nosuch/**"), "{error}");
        assert!(error.is_usage(), "{error}");
    }

    #[test]
    fn a_test_or_example_target_is_never_mutated() {
        // Mutating a test measures the tests' tests, and mutating an example measures nothing at
        // all, since the suite does not run examples.
        let (_directory, root) = workspace();
        let plan = survey(&root, SelectArgs::default());
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();

        assert!(!paths.iter().any(|path| path.contains("examples")), "{paths:?}");
        assert!(!paths.iter().any(|path| path.contains("tests")), "{paths:?}");
        assert!(paths.iter().any(|path| path.ends_with("main.rs")), "{paths:?}");
    }

    #[test]
    fn an_excluded_file_is_dropped_before_it_is_parsed() {
        let (_directory, root) = workspace();
        let plan = survey(
            &root,
            SelectArgs {
                exclude_files: vec!["**/generated.rs".to_owned()],
                ..SelectArgs::default()
            },
        );

        assert!(
            !plan.files.iter().any(|file| file.path.as_str().ends_with("generated.rs")),
            "{:?}",
            plan.files
        );
    }

    #[test]
    fn evidence_only_aliases_and_reexports_do_not_invent_imported_default_proofs() {
        for export in [
            "pub type Artifact = std::time::Duration;",
            "pub use std::time::Duration as Artifact;",
        ] {
            let (_directory, root) = workspace();
            write(
                &root,
                "core/src/lib.rs",
                "mod other; mod exports; use crate::exports::Artifact; \
                 pub fn make() -> Artifact { Artifact::from_secs(5) }",
            );
            write(&root, "core/src/other.rs", "pub struct Artifact;");
            write(&root, "core/src/exports.rs", export);
            for args in [
                SelectArgs {
                    files: vec!["core/src/lib.rs".to_owned()],
                    ..SelectArgs::default()
                },
                SelectArgs {
                    exclude_files: vec!["core/src/exports.rs".to_owned(), "core/src/other.rs".to_owned()],
                    ..SelectArgs::default()
                },
            ] {
                let survey = survey(&root, args);
                for selector in ["all", "fn_value.default"] {
                    let scanned = survey.scan(Some("core"), &Selection::parse(selector).unwrap(), &mut 0).unwrap();
                    assert!(
                        scanned.mutants.iter().all(|mutant| mutant.mutator.as_ref() != "fn_value.default"),
                        "{export}: {selector}"
                    );
                    assert!(
                        scanned
                            .mutants
                            .iter()
                            .all(|mutant| !matches!(mutant.file.as_str(), "core/src/other.rs" | "core/src/exports.rs"))
                    );
                }
            }
        }
    }

    #[test]
    fn file_filters_preserve_default_evidence_without_mutating_evidence_only_files() {
        let (_directory, root) = workspace();
        write(
            &root,
            "core/src/lib.rs",
            "mod model;\nmod generated;\nuse crate::model::{Missing, Ready};\n\
             pub fn missing() -> Missing { Missing }\n\
             pub fn ready() -> Ready { Ready }\n\
             pub fn external() -> std::net::TcpListener { unimplemented!() }\n",
        );
        write(&root, "core/src/model.rs", "pub struct Missing;\npub struct Ready;\n");
        write(
            &root,
            "core/src/generated.rs",
            "impl Default for crate::model::Ready { fn default() -> Self { Self } }\n\
             pub fn helper() -> crate::model::Ready { crate::model::Ready }\n",
        );
        write(
            &root,
            "change.patch",
            "--- a/core/src/lib.rs\n+++ b/core/src/lib.rs\n@@ -4,3 +4,3 @@\n\
             +pub fn missing() -> Missing { Missing }\n\
             +pub fn ready() -> Ready { Ready }\n\
             +pub fn external() -> std::net::TcpListener { unimplemented!() }\n",
        );

        for args in [
            SelectArgs {
                exclude_files: vec!["core/src/generated.rs".to_owned()],
                ..SelectArgs::default()
            },
            SelectArgs {
                files: vec!["core/src/lib.rs".to_owned()],
                ..SelectArgs::default()
            },
            SelectArgs {
                in_diff: Some(root.join("change.patch")),
                ..SelectArgs::default()
            },
        ] {
            let survey = survey(&root, args);
            let selection = Selection::parse("fn_value.default").expect("the registered mutator resolves");
            let scanned = survey.scan(None, &selection, &mut 0).expect("the fixture sources are readable");
            let found: Vec<_> = scanned
                .mutants
                .iter()
                .map(|mutant| (mutant.item_path.as_ref(), mutant.replacement.as_str()))
                .collect();

            assert_eq!(
                found,
                [("ready", "Default::default()")],
                "filters must preserve proven cross-file implementations without guessing defaults for Missing or external types"
            );
            assert!(
                scanned.mutants.iter().all(|mutant| mutant.file.as_str() == "core/src/lib.rs"),
                "evidence-only files must not contribute mutants: {:?}",
                scanned.mutants
            );
        }
    }

    #[test]
    fn an_exclusion_does_not_disable_negative_default_evidence_in_either_package() {
        let (_directory, root) = workspace();
        write(
            &root,
            "core/src/lib.rs",
            "mod generated;\npub struct Shape;\npub fn build() -> Shape { Shape }\n",
        );
        write(
            &root,
            "app/src/main.rs",
            "struct Shape;\nfn build() -> Shape { Shape }\nfn main() {}\n",
        );
        let survey = survey(
            &root,
            SelectArgs {
                exclude_files: vec!["core/src/generated.rs".to_owned()],
                ..SelectArgs::default()
            },
        );
        let selection = Selection::parse("fn_value.default").expect("the registered mutator resolves");
        for package in [None, Some("core"), Some("app")] {
            let scanned = survey.scan(package, &selection, &mut 0).expect("the fixture sources are readable");
            assert!(scanned.mutants.is_empty(), "{:?}", scanned.mutants);
        }
    }

    #[test]
    fn an_unanalyzable_excluded_file_disables_evidence_only_for_its_own_package() {
        let (_directory, root) = workspace();
        write(
            &root,
            "core/src/lib.rs",
            "mod generated;\npub struct Shape;\npub fn build() -> Shape { Shape }\n",
        );
        write(
            &root,
            "core/src/generated.rs",
            &format!(
                "impl Default for crate::Shape {{ fn default() -> Self {{ Self }} }}\n{}",
                too_deep_source()
            ),
        );
        write(
            &root,
            "app/src/main.rs",
            "struct Shape;\nfn build() -> Shape { Shape }\nfn main() {}\n",
        );
        let survey = survey(
            &root,
            SelectArgs {
                exclude_files: vec!["core/src/generated.rs".to_owned()],
                ..SelectArgs::default()
            },
        );
        let selection = Selection::parse("fn_value.default").expect("the registered mutator resolves");
        let scanned = survey
            .scan(None, &selection, &mut 0)
            .expect("a skippable source does not abort discovery");
        assert_eq!(scanned.skipped.len(), 1, "{:?}", scanned.skipped);
        assert!(scanned.mutants.is_empty(), "{:?}", scanned.mutants);
    }

    /// A diff path that cannot be read at all has to fail the survey up front, naming the diff,
    /// rather than falling through to a scan that silently behaves as though `--in-diff` had never
    /// been given: a run over the wrong set of lines because a diff path was mistyped is far harder
    /// to notice than an error at start-up.
    #[test]
    fn a_diff_that_cannot_be_read_fails_the_survey_rather_than_being_ignored() {
        let (_directory, root) = workspace();

        let error = Survey::new(
            &SelectArgs {
                dir: root.clone(),
                in_diff: Some(root.join("no-such.patch")),
                ..SelectArgs::default()
            },
            None,
        )
        .expect_err("the diff file does not exist");

        assert!(error.to_string().contains("no-such.patch"), "{error}");
    }

    #[test]
    fn a_file_the_diff_never_mentions_is_dropped_before_it_is_parsed() {
        // Unchanged files supply declaration evidence but do not enter the mutation selection.
        let (_directory, root) = workspace();

        write(
            &root,
            "change.patch",
            "--- a/core/src/lib.rs\n+++ b/core/src/lib.rs\n@@ -1,2 +1,2 @@\n one\n+    a + b\n",
        );

        let plan = survey(
            &root,
            SelectArgs {
                in_diff: Some(root.join("change.patch")),
                ..SelectArgs::default()
            },
        );

        assert_eq!(plan.files.len(), 1, "{:?}", plan.files);
        assert!(plan.files[0].path.as_str().ends_with("lib.rs"), "{:?}", plan.files);
    }

    /// `diff.mnemonicPrefix` is a setting a developer turns on once and forgets, and every diff
    /// they produce afterwards carries `i/` and `w/` instead of `a/` and `b/`. Selecting nothing
    /// from such a diff is indistinguishable from a change that touched no code.
    #[test]
    fn a_diff_written_with_mnemonic_prefixes_selects_the_same_files() {
        let (_directory, root) = workspace();

        write(
            &root,
            "change.patch",
            "diff --git i/core/src/lib.rs w/core/src/lib.rs\n--- i/core/src/lib.rs\n+++ w/core/src/lib.rs\n@@ -1,2 +1,2 @@\n one\n+    a + b\n",
        );

        let plan = survey(
            &root,
            SelectArgs {
                in_diff: Some(root.join("change.patch")),
                ..SelectArgs::default()
            },
        );

        assert_eq!(plan.files.len(), 1, "{:?}", plan.files);
        assert!(plan.files[0].path.as_str().ends_with("lib.rs"), "{:?}", plan.files);
    }

    /// A diff naming files this workspace does not have was not understood, and a survey that
    /// shrugged and selected nothing would hand the run an empty population and a perfect score.
    #[test]
    fn a_diff_that_names_nothing_in_this_workspace_fails_the_survey() {
        let (_directory, root) = workspace();

        write(
            &root,
            "change.patch",
            "--- a/elsewhere/src/lib.rs\n+++ b/elsewhere/src/lib.rs\n@@ -1,2 +1,2 @@\n one\n+    a + b\n",
        );

        let error = Survey::new(
            &SelectArgs {
                dir: root.clone(),
                in_diff: Some(root.join("change.patch")),
                ..SelectArgs::default()
            },
            None,
        )
        .expect_err("a diff that names no file here must not pass for an empty change");

        assert!(error.is_usage(), "{error}");
        assert!(error.to_string().contains("elsewhere/src/lib.rs"), "{error}");
    }

    /// A diff that touched only files this run does not mutate is understood perfectly well, and
    /// selecting nothing is the right answer to it.
    #[test]
    fn a_diff_that_touches_no_source_file_selects_nothing_without_failing() {
        let (_directory, root) = workspace();

        write(
            &root,
            "change.patch",
            "--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1,2 +1,2 @@\n one\n+two\n",
        );

        let plan = survey(
            &root,
            SelectArgs {
                in_diff: Some(root.join("change.patch")),
                ..SelectArgs::default()
            },
        );

        assert!(plan.files.is_empty(), "{:?}", plan.files);

        let mut ordinals = 0;
        let scanned = plan
            .scan(None, &Selection::parse("all").expect("selection"), &mut ordinals)
            .expect("an empty population still completes its worker barriers");

        assert!(scanned.mutants.is_empty());
        assert_eq!(ordinals, 0);
    }

    #[test]
    fn a_changed_file_still_only_yields_mutants_on_the_changed_lines() {
        // A changed line usually sits among many that were not touched. Mutating the whole file
        // would report on code the change never went near.
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\npub fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        );
        write(
            &root,
            "change.patch",
            "--- a/core/src/lib.rs\n+++ b/core/src/lib.rs\n@@ -1,2 +1,2 @@\n head\n+    a + b\n",
        );

        let plan = survey(
            &root,
            SelectArgs {
                in_diff: Some(root.join("change.patch")),
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );

        let mut ordinals = 0;
        let scanned = plan
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect("the fixture must scan");

        assert!(!scanned.mutants.is_empty(), "the changed line yields nothing");
        // Whole-extent matching: every yielded mutant must span the touched line 2 -- `add`'s
        // whole-body value mutants run lines 1..3 and its `a + b` mutants sit on line 2 -- while
        // nothing from `sub`, four lines below and never touched, is pulled in.
        assert!(
            scanned.mutants.iter().all(|mutant| mutant.line <= 2 && mutant.end_line >= 2),
            "{:?}",
            scanned.mutants
        );
        assert!(
            scanned.mutants.iter().all(|mutant| &*mutant.item_path == "add"),
            "{:?}",
            scanned.mutants
        );
    }

    #[test]
    fn name_patterns_match_the_control_encoded_listing() {
        let name = "src/line\n\t\u{1b}.rs:1:1: add: replace + with - [arith.add_to_sub]";
        let encoded = crate::report::encode_controls(name);
        assert!(encoded.contains(r"\n\t\e"), "{encoded}");

        let visible_escapes = RegexSet::new([r"\\n\\t\\e"]).expect("visible control escapes form a valid regex");
        assert!(matches_displayed_name(&visible_escapes, name));

        let raw_controls = RegexSet::new(["\n\t\u{1b}"]).expect("raw control characters form a valid regex");
        assert!(!matches_displayed_name(&raw_controls, name));
    }

    #[test]
    fn a_name_pattern_selects_only_mutants_in_the_matching_function() {
        let add = Mutant {
            item_path: "add".to_owned().into(),
            outcome: Outcome::Pending,
            ..crate::fixtures::mutant()
        };
        let quiet = Mutant {
            item_path: "quiet".to_owned().into(),
            outcome: Outcome::Ignored,
            suppression: Some(Suppression {
                channel: Channel::Attribute,
                reason: None,
                tag: None,
                line: None,
            }),
            ..crate::fixtures::mutant()
        };
        let mut suppressed = vec![quiet.clone()];
        let marker = RegexSet::new([r"\[suppressed: attribute\]$"]).expect("the listing marker is a valid regex");
        retain_name_matches(&mut suppressed, &marker);
        assert_eq!(suppressed.len(), 1);
        assert!(suppressed[0].selection_name().ends_with(" [suppressed: attribute]"));

        let mut mutants = vec![add, quiet];
        let patterns = RegexSet::new([": add: "]).expect("function name is a valid regex");

        retain_name_matches(&mut mutants, &patterns);

        assert_eq!(mutants.len(), 1);
        assert_eq!(mutants[0].item_path.as_ref(), "add");
        assert_eq!(suppressed_count(&mutants), 0);
    }

    #[test]
    fn repeated_name_patterns_match_either_pattern() {
        let mut mutants = vec![
            Mutant {
                item_path: "add".to_owned().into(),
                ..crate::fixtures::mutant()
            },
            Mutant {
                item_path: "main".to_owned().into(),
                ..crate::fixtures::mutant()
            },
        ];
        let patterns = RegexSet::new(["does_not_match", ": main: "]).expect("both patterns are valid");

        retain_name_matches(&mut mutants, &patterns);

        assert_eq!(mutants.len(), 1);
        assert_eq!(mutants[0].item_path.as_ref(), "main");
    }

    #[test]
    fn invalid_name_pattern_is_a_usage_error() {
        let error = Survey::new(
            &SelectArgs {
                dir: Utf8PathBuf::from("unused-with-invalid-regex"),
                name_patterns: vec!["[".to_owned()],
                ..SelectArgs::default()
            },
            None,
        )
        .expect_err("an invalid regex must fail before scanning");

        assert!(error.is_usage(), "{error}");
        assert!(error.to_string().contains("invalid --re pattern"), "{error}");
    }

    #[test]
    fn a_mutant_is_selected_by_its_whole_extent_not_just_its_first_line() {
        // A mutation site can span several lines -- a call, match, or binary expression broken
        // across them. A change that edits an interior line of such a site has changed that site,
        // so its mutants must be selected even though the line the diff touched is neither the one
        // the site starts on nor the one the report will name.
        let (_directory, root) = workspace();

        write(
            &root,
            "core/src/lib.rs",
            "pub fn add(a: i32, b: i32, c: i32) -> i32 {\n    a\n        + b\n        + c\n}\n",
        );
        // The only added line is line 3, `+ b`, an interior line of the `a + b + c` expression
        // whose site runs from line 2 to line 4.
        write(
            &root,
            "change.patch",
            "--- a/core/src/lib.rs\n+++ b/core/src/lib.rs\n@@ -2,3 +2,3 @@\n     a\n-        + x\n+        + b\n         + c\n",
        );

        let plan = survey(
            &root,
            SelectArgs {
                in_diff: Some(root.join("change.patch")),
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );

        let mut ordinals = 0;
        let scanned = plan
            .scan(None, &Selection::parse("all").expect("every mutator resolves"), &mut ordinals)
            .expect("the fixture must scan");

        // Selecting a site by only its first line would attribute every mutant to line 2 and, since
        // the diff never touched line 2, drop them all.
        assert!(!scanned.mutants.is_empty(), "a site edited on an interior line was dropped");
        assert!(
            scanned.mutants.iter().any(|mutant| mutant.line == 2 && mutant.end_line >= 3),
            "no multi-line site reached the touched interior line: {:?}",
            scanned.mutants
        );
        // Every surviving mutant must genuinely span the touched line 3, start to end.
        assert!(
            scanned.mutants.iter().all(|mutant| mutant.line <= 3 && mutant.end_line >= 3),
            "{:?}",
            scanned.mutants
        );
    }

    #[test]
    fn an_exact_mutant_filter_retains_only_the_requested_identity() {
        let (_directory, root) = workspace();
        let mut survey = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );
        let selection = Selection::parse("all").expect("every mutator resolves");
        let mut ordinals = 0;
        let first = survey.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let wanted = first.mutants.first().expect("the fixture yields a mutant").id.clone();

        let mut retained = HashSet::default();
        let _inserted = retained.insert(wanted.clone());
        survey.retain_only(retained);

        let mut ordinals = 0;
        let filtered = survey
            .scan(None, &selection, &mut ordinals)
            .expect("the filtered fixture must scan");

        assert_eq!(filtered.mutants.len(), 1, "{:?}", filtered.mutants);
        assert_eq!(filtered.mutants[0].id, wanted);
        assert_eq!(ordinals, 1);
    }

    #[test]
    fn a_mutant_an_earlier_report_settled_is_kept_with_its_verdict_and_never_run() {
        // Incremental execution exists so a second run costs only the mutants that were still open, and a
        // settled mutant therefore takes no ordinal and no shard slot. It stays in the population
        // wearing the verdict it earned, because the score is a claim about the population: a run
        // that dropped them would report on the subset it retried and call that the score.
        let (_directory, root) = workspace();
        let mut plan = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );

        let selection = Selection::parse("all").expect("every mutator resolves");
        let mut ordinals = 0;
        let first = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let settled: HashMap<MutantId, Outcome> = first.mutants.iter().map(|mutant| (mutant.id.clone(), Outcome::Killed)).collect();

        assert!(!settled.is_empty(), "the fixture yielded no mutants to settle");

        plan.settle(settled.clone());

        let mut ordinals = 0;
        let second = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");

        assert_eq!(second.mutants.len(), first.mutants.len());
        assert_eq!(second.settled_out, settled.len());
        assert_eq!(ordinals, 0, "a settled mutant is not work and must take no ordinal");
        assert!(
            second.mutants.iter().all(|mutant| mutant.outcome == Outcome::Killed),
            "{:?}",
            second.mutants
        );
        assert_eq!(crate::model::Summary::of(&second.mutants).scored(), Some(100.0));
    }

    #[test]
    fn a_reused_compile_error_keeps_its_reason() {
        let (_directory, root) = workspace();
        let mut plan = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );
        let selection = Selection::parse("all").expect("every mutator resolves");
        let mut ordinals = 0;
        let first = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let id = first.mutants.first().expect("the fixture yields a mutant").id.clone();
        plan.settle_recorded(HashMap::from_iter([(
            id.clone(),
            crate::discover::Settled {
                outcome: Outcome::CompileError,
                compiler_reason: Some("rustc E0308: mismatched types".to_owned()),
                killed_by: None,
                killer: None,
            },
        )]));

        let mut ordinals = 0;
        let second = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let reused = second
            .mutants
            .iter()
            .find(|mutant| mutant.id == id)
            .expect("settled mutant remains");

        assert_eq!(reused.outcome, Outcome::CompileError);
        assert_eq!(reused.note.as_deref(), Some("rustc E0308: mismatched types"));
    }

    #[test]
    fn a_reused_kill_keeps_its_full_killer_identity() {
        let (_directory, root) = workspace();
        let mut plan = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );
        let selection = Selection::parse("all").expect("every mutator resolves");
        let mut ordinals = 0;
        let first = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let id = first.mutants.first().expect("the fixture yields a mutant").id.clone();
        let killer = crate::discover::Killer {
            package: "core".to_owned(),
            target: "integration".to_owned(),
            test: "tests::caught".to_owned(),
        };
        plan.settle_recorded(HashMap::from_iter([(
            id.clone(),
            crate::discover::Settled {
                outcome: Outcome::Killed,
                compiler_reason: None,
                killed_by: Some(killer.test.clone()),
                killer: Some(killer.clone()),
            },
        )]));

        let mut ordinals = 0;
        let second = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let reused = second
            .mutants
            .iter()
            .find(|mutant| mutant.id == id)
            .expect("settled mutant remains");

        assert_eq!(reused.killed_by.as_deref(), Some(killer.test.as_str()));
        assert_eq!(
            reused.killer,
            Some(crate::model::KillerIdentity {
                package: killer.package,
                target: killer.target,
                test: killer.test,
            })
        );
    }

    #[test]
    fn a_reused_legacy_kill_keeps_its_test_name() {
        let (_directory, root) = workspace();
        let mut plan = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );
        let selection = Selection::parse("all").expect("every mutator resolves");
        let mut ordinals = 0;
        let first = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let id = first.mutants.first().expect("the fixture yields a mutant").id.clone();
        plan.settle_recorded(HashMap::from_iter([(
            id.clone(),
            crate::discover::Settled {
                outcome: Outcome::Killed,
                compiler_reason: None,
                killed_by: Some("tests::legacy".to_owned()),
                killer: None,
            },
        )]));

        let mut ordinals = 0;
        let second = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let reused = second
            .mutants
            .iter()
            .find(|mutant| mutant.id == id)
            .expect("settled mutant remains");

        assert_eq!(reused.killed_by.as_deref(), Some("tests::legacy"));
        assert_eq!(reused.killer, None);
    }

    /// Only the mutants the report actually settled are carried; the rest are work again, and the
    /// population the second run scores is the same one the first run faced.
    #[test]
    fn an_unsettled_mutant_is_still_work_in_an_iterative_run() {
        let (_directory, root) = workspace();
        let mut plan = survey(
            &root,
            SelectArgs {
                packages: vec!["core".to_owned()],
                ..SelectArgs::default()
            },
        );

        let selection = Selection::parse("all").expect("every mutator resolves");
        let mut ordinals = 0;
        let first = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");
        let live: Vec<&Mutant> = first.mutants.iter().filter(|mutant| mutant.ordinal > 0).collect();

        assert!(live.len() > 1, "the fixture needs more than one live mutant");

        let settled: HashMap<MutantId, Outcome> = live.iter().skip(1).map(|mutant| (mutant.id.clone(), Outcome::Killed)).collect();

        plan.settle(settled.clone());

        let mut ordinals = 0;
        let second = plan.scan(None, &selection, &mut ordinals).expect("the fixture must scan");

        assert_eq!(second.mutants.len(), first.mutants.len());
        assert_eq!(second.settled_out, settled.len());
        assert_eq!(ordinals, 1, "only the mutant that is still open is work");
    }

    #[test]
    fn a_feature_selection_is_carried_into_the_metadata_it_surveys() {
        // Discovering under one feature set and compiling under another would place guards in files
        // the compiler never sees, so every form of feature selection has to reach cargo.
        let (_directory, root) = workspace();
        write(
            &root,
            "core/Cargo.toml",
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [features]\ndefault = [\"extra\"]\nextra = []\nother = []\n",
        );

        for (features, expected) in [
            (
                FeatureArgs {
                    all_features: true,
                    ..FeatureArgs::default()
                },
                vec![MetadataFeatureOption::All],
            ),
            (
                FeatureArgs {
                    no_default_features: true,
                    ..FeatureArgs::default()
                },
                vec![MetadataFeatureOption::NoDefault],
            ),
            (
                FeatureArgs {
                    features: vec!["core/other, ".to_owned()],
                    ..FeatureArgs::default()
                },
                vec![MetadataFeatureOption::Some(vec!["core/other".to_owned()])],
            ),
        ] {
            assert_eq!(metadata_feature_options(&features), expected, "{features:?}");

            let metadata = load_metadata(&root, &features).expect("the fixture workspace must produce metadata");

            assert_eq!(metadata.workspace_packages().len(), 2, "{features:?}");
        }
    }

    /// A workspace whose binary target only exists when a feature turns it on.
    ///
    /// The gated binary sits in a directory of its own, because the walk that follows a target is
    /// by directory: a `[[bin]]` beside `lib.rs` has its file reached through the library's own
    /// walk whether or not cargo builds the binary.
    fn gated_workspace() -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(&root, "Cargo.toml", "[workspace]\nmembers = [\"gated\"]\nresolver = \"3\"\n");
        write(
            &root,
            "gated/Cargo.toml",
            concat!(
                "[package]\nname = \"gated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n",
                "[features]\ncli = []\n\n",
                "[lib]\nname = \"gated\"\npath = \"src/lib.rs\"\n\n",
                "[[bin]]\nname = \"gated-cli\"\npath = \"cli/main.rs\"\nrequired-features = [\"cli\"]\n\n",
                "[[bin]]\nname = \"gated-plain\"\npath = \"plain/main.rs\"\n",
            ),
        );
        write(
            &root,
            "gated/src/lib.rs",
            concat!(
                "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n",
                "#[cfg(feature = \"cli\")]\npub fn only_with_cli(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
            ),
        );
        write(&root, "gated/cli/main.rs", "fn main() {\n    let _ = 1 + 1;\n}\n");
        write(&root, "gated/plain/main.rs", "fn main() {\n    let _ = 2 + 2;\n}\n");

        (directory, root)
    }

    /// Cargo does not build a binary whose `required-features` are off, so neither does the survey.
    ///
    /// Every mutant in such a target is unviable: the file is never compiled, so nothing can switch
    /// a guard in it on and nothing can kill it. They arrive as build errors instead, and the
    /// rollback loop pays for a round of them before withdrawing the lot.
    #[test]
    fn a_binary_whose_required_features_are_off_is_not_surveyed() {
        let (_directory, root) = gated_workspace();
        let survey = survey(&root, SelectArgs::default());
        let listed: Vec<&Utf8PathBuf> = survey.files.iter().map(|file| &file.path).collect();

        assert!(listed.contains(&&Utf8PathBuf::from("gated/src/lib.rs")), "{listed:?}");
        assert!(listed.contains(&&Utf8PathBuf::from("gated/plain/main.rs")), "{listed:?}");
        assert!(!listed.contains(&&Utf8PathBuf::from("gated/cli/main.rs")), "{listed:?}");
    }

    /// The same target, with the feature it asks for turned on, is built and therefore surveyed.
    #[test]
    fn a_binary_whose_required_features_are_on_is_surveyed_like_any_other() {
        let (_directory, root) = gated_workspace();
        let survey = survey(
            &root,
            SelectArgs {
                features: FeatureArgs {
                    all_features: true,
                    ..FeatureArgs::default()
                },
                ..SelectArgs::default()
            },
        );
        let listed: Vec<&Utf8PathBuf> = survey.files.iter().map(|file| &file.path).collect();

        assert!(listed.contains(&&Utf8PathBuf::from("gated/src/lib.rs")), "{listed:?}");
        assert!(listed.contains(&&Utf8PathBuf::from("gated/plain/main.rs")), "{listed:?}");
        assert!(listed.contains(&&Utf8PathBuf::from("gated/cli/main.rs")), "{listed:?}");
    }

    /// A feature selector reaches cargo through `-C`/`--cargo-arg` and through `gamma.toml`'s
    /// `cargo_args`, and cargo then really builds with it — so a closure that reads only the typed
    /// arguments describes a build nobody runs. The gated binary leaves the population whole and
    /// every item behind the feature is judged absent, both of which raise the score.
    #[test]
    fn a_feature_selector_in_the_passthrough_arguments_reaches_the_closure() {
        let (_directory, root) = gated_workspace();
        let selected = CargoOptions {
            extra: vec!["--features".to_owned(), "cli".to_owned()],
            ..CargoOptions::default()
        };

        let survey = Survey::for_build(
            &SelectArgs {
                dir: root.clone(),
                ..SelectArgs::default()
            },
            None,
            &selected,
        )
        .expect("the fixture workspace must survey");
        let listed: Vec<&Utf8PathBuf> = survey.files.iter().map(|file| &file.path).collect();

        assert!(listed.contains(&&Utf8PathBuf::from("gated/cli/main.rs")), "{listed:?}");

        let items = mutated_items(&root, &selected);

        assert!(items.iter().any(|item| item.contains("only_with_cli")), "{items:?}");

        // The control: with no selector anywhere, cargo builds neither, and neither does the survey.
        let plain = mutated_items(&root, &CargoOptions::default());

        assert!(!plain.iter().any(|item| item.contains("only_with_cli")), "{plain:?}");
    }

    /// A `dependency/feature` requirement is not something the per-package closure can answer, so
    /// the target is kept rather than dropped on a guess. Losing a target that is built is worse
    /// than keeping one that is not: the first silently shrinks the population, the second costs a
    /// rollback round.
    #[test]
    fn a_required_feature_decides_a_binary_only_when_the_closure_can_answer() {
        let (_directory, root) = gated_workspace();
        let metadata = load_metadata(&root, &FeatureArgs::default()).expect("the fixture workspace must produce metadata");
        let packages = metadata.workspace_packages();
        let package = packages.first().expect("the fixture workspace has one member");
        let gated = package
            .targets
            .iter()
            .find(|target| target.name == "gated-cli")
            .expect("the fixture declares the gated binary");

        assert!(
            !is_mutable_target(gated, Some(&Vec::new())),
            "cargo does not build it with the feature off"
        );
        assert!(is_mutable_target(gated, Some(&vec!["cli".to_owned()])));

        // A package the closure never described leaves the requirement unproven, and an unproven
        // requirement does not take a target out of the population.
        assert!(is_mutable_target(gated, None));

        let mut cross = (*gated).clone();

        cross.required_features = vec!["serde/derive".to_owned()];

        assert!(is_mutable_target(&cross, Some(&Vec::new())));
    }

    /// A workspace whose items are gated on the things the build decides.
    ///
    /// One item per facet: the profile's `debug_assertions`, its negation, the target, and a
    /// predicate that only a `--cfg` in the build's flags can satisfy. A survey that probed a bare
    /// host compile in the default profile would answer the first correctly and the rest wrong.
    fn predicate_workspace() -> (TempDir, Utf8PathBuf) {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");

        write(&root, "Cargo.toml", "[workspace]\nmembers = [\"probe\"]\nresolver = \"3\"\n");
        write(
            &root,
            "probe/Cargo.toml",
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            &root,
            "probe/src/lib.rs",
            concat!(
                "#[cfg(debug_assertions)]\npub fn debug_only(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n",
                "#[cfg(not(debug_assertions))]\npub fn release_only(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n",
                "#[cfg(target_os = \"solaris\")]\npub fn solaris_only(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n",
                "#[cfg(gamma_probe)]\npub fn custom_only(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
            ),
        );

        (directory, root)
    }

    /// The items that yield a mutant when this workspace is surveyed for this build.
    fn mutated_items(root: &Utf8Path, cargo: &CargoOptions) -> Vec<String> {
        mutated_items_with_assertions(root, cargo, None)
    }

    fn mutated_items_with_assertions(root: &Utf8Path, cargo: &CargoOptions, debug_assertions: Option<bool>) -> Vec<String> {
        let mut survey = Survey::for_build(
            &SelectArgs {
                dir: root.to_owned(),
                ..SelectArgs::default()
            },
            None,
            cargo,
        )
        .expect("the fixture workspace must survey");

        if let Some(debug_assertions) = debug_assertions {
            let mut features = HashMap::default();

            let _old = features.insert("probe".to_owned(), Vec::new());
            survey.cfgs = Cfgs::new(
                &crate::cfg::for_build(&crate::cfg::Build {
                    debug_assertions: Some(debug_assertions),
                    ..crate::cfg::Build::default()
                })
                .expect("the host compiler must describe its cfg predicates"),
                &features,
            );
        }

        let mut ordinals = 0;
        let scanned = survey
            .scan(None, &Selection::parse("arith.add_to_sub").expect("selection"), &mut ordinals)
            .expect("the fixture must scan");

        scanned.mutants.iter().map(|mutant| mutant.item_path.to_string()).collect()
    }

    /// The profile decides `debug_assertions`, so it decides which half of that gate is compiled.
    #[test]
    fn the_profile_decides_which_half_of_a_debug_assertions_gate_is_surveyed() {
        let (_directory, root) = predicate_workspace();
        let debug = mutated_items_with_assertions(&root, &CargoOptions::default(), Some(true));
        let release = mutated_items_with_assertions(
            &root,
            &CargoOptions {
                profile: Some("release".to_owned()),
                ..CargoOptions::default()
            },
            Some(false),
        );

        assert!(debug.iter().any(|item| item.contains("debug_only")), "{debug:?}");
        assert!(!debug.iter().any(|item| item.contains("release_only")), "{debug:?}");
        assert!(release.iter().any(|item| item.contains("release_only")), "{release:?}");
        assert!(!release.iter().any(|item| item.contains("debug_only")), "{release:?}");
    }

    /// A build for another target compiles that target's code, and so surveys it.
    ///
    /// The triple is one every toolchain knows how to describe and no CI host runs, so the item is
    /// absent by default and present only because the build asked for it. Nothing is compiled here:
    /// `rustc --print cfg` answers for a target whose standard library is not installed.
    #[test]
    fn a_cross_target_build_surveys_the_code_that_target_compiles() {
        let (_directory, root) = predicate_workspace();
        let host = mutated_items(&root, &CargoOptions::default());
        let elsewhere = mutated_items(
            &root,
            &CargoOptions {
                extra: vec!["--target".to_owned(), "x86_64-pc-solaris".to_owned()],
                ..CargoOptions::default()
            },
        );

        assert!(!host.iter().any(|item| item.contains("solaris_only")), "{host:?}");
        assert!(elsewhere.iter().any(|item| item.contains("solaris_only")), "{elsewhere:?}");
    }

    /// A predicate that only the build's own flags define is present exactly when they define it.
    #[test]
    fn a_custom_predicate_from_the_build_flags_is_surveyed_as_present() {
        const CHILD: &str = "CARGO_GAMMA_CONFIG_RUSTFLAGS_TEST_CHILD";

        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("the test executable has a path"))
                .args([
                    "--exact",
                    "discover::survey::tests::a_custom_predicate_from_the_build_flags_is_surveyed_as_present",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_BUILD_RUSTFLAGS")
                .status()
                .expect("the isolated test process runs");

            assert!(status.success(), "{status}");
            return;
        }

        let (_directory, root) = predicate_workspace();
        let plain = mutated_items(&root, &CargoOptions::default());

        assert!(!plain.iter().any(|item| item.contains("custom_only")), "{plain:?}");

        write(&root, ".cargo/config.toml", "[build]\nrustflags = [\"--cfg\", \"gamma_probe\"]\n");
        assert_offline_configuration(&root);

        let flagged = mutated_items(&root, &CargoOptions::default());

        assert!(flagged.iter().any(|item| item.contains("custom_only")), "{flagged:?}");
    }

    #[test]
    fn metadata_that_cannot_be_read_names_the_directory() {
        let directory = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the temporary path is not UTF-8");
        let error = load_metadata(&root, &FeatureArgs::default()).expect_err("a directory with no manifest has no metadata");

        assert!(error.to_string().contains(root.as_str()), "{error}");
    }
}
