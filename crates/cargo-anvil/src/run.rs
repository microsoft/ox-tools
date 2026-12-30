// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Top-level `update` driver.
//!
//! Orchestrates: workspace discovery, manifest load, backend resolution,
//! emitter invocation, plan accumulation, and final apply/summarize.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::{env, io};

use ohno::{AppError, IntoAppError as _, app_err, bail};
use tracing::info;

use crate::anvil::artifacts;
use crate::anvil::artifacts::region::{DELTA_REGION_ID, SPELLOTRON_REGION_ID, WORKSPACE_SPELLOTRON_REGION_ID};
use crate::backend::{self, Backend};
use crate::catalog::Catalog;
use crate::catalog::artifact::{Artifact, ComposedHost, HostSelector, RegionSpec};
use crate::checksum::{checksum_str, normalize_line_endings};
use crate::cli::Cli;
use crate::decision::{Decision, RemovalDecision, decide_removal};
use crate::emit::managed_region::plan_managed_region_with_scanner;
use crate::emit::{ManagedRegionRequest, RefusalRemedy, plan_owned_file, toml_introduction_refusal};
use crate::io::{read_file_if_present, resolve_existing_case_insensitive};
use crate::manifest::Manifest;
use crate::plan::{Plan, PlanItem, Target};
#[cfg(test)]
use crate::region::upsert_region;
use crate::region::{
    CommentSyntax, HostScanner, MarkerRepair, RegionPlacement, find_region, legacy_lint_region_id, lint_region_placement,
    metadata_region_placement, raw_marker_line_present, remove_region, xml_comment_scan_failed, xml_document_root,
};
use crate::workspace::{self, Workspace};

/// Outcome of an `update` invocation.
#[derive(Debug)]
pub struct RunOutcome {
    /// The plan that was built.
    pub plan: Plan,
    /// The manifest as it existed before this run (useful for the
    /// categorized summary so `Will create` and `Will update` can be
    /// distinguished, and so stale entries can be enumerated).
    pub previous_manifest: Manifest,
    /// Whether the plan was actually applied to disk.
    pub applied: bool,
    /// The resolved backend set.
    pub backends: Vec<Backend>,
}

/// Run the parsed CLI.
///
/// # Errors
///
/// Returns an error when the underlying update flow fails.
pub fn run(catalog: &Catalog, cli: &Cli) -> Result<i32, AppError> {
    run_with_current_dir(catalog, cli, env::current_dir())
}

fn run_with_current_dir(catalog: &Catalog, cli: &Cli, current_dir: io::Result<PathBuf>) -> Result<i32, AppError> {
    let outcome = run_update(catalog, cli, &current_dir?)?;
    print!("{}", outcome.plan.summary(Some(&outcome.previous_manifest)));
    Ok(if cli.dry_run { outcome.plan.dry_run_exit_code() } else { 0 })
}

/// Run the update flow at the Git root containing `start_dir`, discovering
/// its Cargo workspace separately.
///
/// Without Git, uses the enclosing Cargo root. Returns the CLI outcome without
/// exiting the process.
///
/// # Errors
///
/// Propagates errors from any subsystem (workspace discovery, manifest
/// I/O, emitter, plan application).
pub fn run_update(catalog: &Catalog, args: &Cli, start_dir: &Path) -> Result<RunOutcome, AppError> {
    let root = workspace::find_repository_root(start_dir)?;
    let mut io = crate::io::RepositoryIo::new(&root);
    update_with_backend_resolution(catalog, args, &mut io, || {
        let backends = backend::resolve(&args.backends, args.no_backends, &root)?;
        info!(
            repo_root = %root.display(),
            backends = ?backends.iter().map(|b| b.name()).collect::<Vec<_>>(),
            dry_run = args.dry_run,
            "anvil"
        );
        Ok(backends)
    })
    .into_app_err_with(|| format!("in repository {}", root.display()))
}

pub(crate) fn update_with_io(
    catalog: &Catalog,
    options: &crate::UpdateOptions,
    io: &mut dyn crate::UpdateIo,
) -> Result<RunOutcome, AppError> {
    let mut backends = options.backends.clone();
    backends.sort_unstable();
    backends.dedup();
    let args = Cli {
        dry_run: options.dry_run,
        force: options.force,
        ..Cli::default()
    };
    update_with_backend_resolution(catalog, &args, io, || Ok(backends))
}

fn update_with_backend_resolution(
    catalog: &Catalog,
    args: &Cli,
    io: &mut dyn crate::UpdateIo,
    backends: impl FnOnce() -> Result<Vec<Backend>, AppError>,
) -> Result<RunOutcome, AppError> {
    let shared = std::cell::RefCell::new(io);
    let root = PathBuf::new();
    run_update_with(
        catalog,
        args,
        &root,
        |_| {
            let current = shared.borrow().read_file(Path::new(crate::manifest::MANIFEST_FILE_NAME))?;
            let legacy = shared.borrow().read_file(Path::new(crate::manifest::LEGACY_MANIFEST_FILE_NAME))?;
            let legacy_present = legacy.is_some();
            let manifest = Manifest::from_sources(
                current,
                legacy,
                crate::manifest::MANIFEST_FILE_NAME,
                crate::manifest::LEGACY_MANIFEST_FILE_NAME,
            )?;
            Ok((root.clone(), manifest, legacy_present))
        },
        |root, manifest| {
            let io = shared.borrow();
            let io = &**io;
            // #[gamma::skip(try.propagate_to_unwrap, reason = "promotion_errors_stop_before_planning verifies that deferred-state I/O errors are returned without publication; distinguishing this propagation boundary from panic adds no supported behavior")]
            promote_accepted_files(io, root, manifest)?;
            let workspace = workspace::load_workspace_with_io(io)?;
            if let Some(directory) = Path::new(&workspace.manifest_relpath)
                .parent()
                .filter(|directory| !directory.as_os_str().is_empty())
            {
                for name in [crate::manifest::MANIFEST_FILE_NAME, crate::manifest::LEGACY_MANIFEST_FILE_NAME] {
                    let path = directory.join(name);
                    if io.read_file(&path)?.is_some() {
                        bail!(
                            "existing workspace-local Anvil ownership at {}; \
                             refusing to create a second generated tree at the Git repository root. \
                             Preserve user edits and retire the workspace-local generated files and \
                             managed regions recorded by that manifest. Then remove the workspace-local \
                             .anvil/manifest.toml and .anvil.lock if present before rerunning. No files were changed.",
                            path.display()
                        );
                    }
                }
            }
            let backends = backends()?;
            let mut hosts = HostTextCache {
                io: Some(io),
                ..HostTextCache::default()
            };
            let plan = build_plan_with_hosts(root, &workspace, manifest, &backends, catalog, &mut hosts)?;
            Ok((plan, backends))
        },
        |path| shared.borrow().read_file(path),
        |root, plan, next| {
            plan.apply_files_with(
                root,
                (
                    |root, path| crate::io::resolve_with_io(&**shared.borrow(), root, path),
                    |root, path| Ok(root.join(path)),
                    |path, text| shared.borrow_mut().write_file(path, text),
                    |path| shared.borrow_mut().remove_file(path),
                ),
            )?;
            shared
                .borrow_mut()
                .write_file(Path::new(crate::manifest::MANIFEST_FILE_NAME), &next.to_toml())?;
            match shared
                .borrow_mut()
                .remove_file(Path::new(crate::manifest::LEGACY_MANIFEST_FILE_NAME))
            {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).into_app_err("failed to retire legacy manifest"),
            }
        },
    )
}

// The comparison read is distinct from initial manifest discovery: a late read failure must
// stop publication even after planning has succeeded. Injecting both boundaries pins that order.
fn run_update_with(
    catalog: &Catalog,
    args: &Cli,
    start_dir: &Path,
    discover: impl FnOnce(&Path) -> Result<(PathBuf, Manifest, bool), AppError>,
    plan_update: impl FnOnce(&Path, &mut Manifest) -> Result<(Plan, Vec<Backend>), AppError>,
    read_manifest: impl FnOnce(&Path) -> Result<Option<String>, AppError>,
    publish: impl FnOnce(&Path, &Plan, &Manifest) -> Result<(), AppError>,
) -> Result<RunOutcome, AppError> {
    let (repo_root, mut manifest, legacy_manifest_present) = discover(start_dir)?;
    let previous_manifest = manifest.clone();

    // The single-tool guard: a repository is managed by exactly one
    // anvil-family tool. If the lock records a *different* tool, refuse
    // before doing any other work — content-free, and honored even under
    // --dry-run — unless --force is passed to switch ownership to this tool.
    // A lock with no `tool` field (first run, or a legacy pre-split lock) is
    // never blocked.
    //
    // This runs immediately after loading the lock and before
    // `load_workspace`, so a mismatched lock reliably refuses regardless of
    // the workspace shape — the wrong tool never reaches workspace/member
    // parsing, which could otherwise surface unrelated errors first.
    enforce_single_tool_guard(catalog, args, &manifest)?;

    let (mut plan, backends) = plan_update(&repo_root, &mut manifest)?;
    let mut next = plan.projected_manifest(&manifest);
    next.tool = Some(catalog.cli().subcommand.clone());
    next.tool_version = Some(catalog.cli().version.clone());
    next.catalog_checksum = Some(catalog.checksum());

    let expected_manifest = next.to_toml();
    let manifest_is_current = manifest_matches(read_manifest(&Manifest::path_for(&repo_root)), &expected_manifest)?;
    plan.set_manifest_update_required(!manifest_is_current || legacy_manifest_present);

    let applied = !args.dry_run;
    if applied {
        publish(&repo_root, &plan, &next)?;
    }

    Ok(RunOutcome {
        plan,
        previous_manifest,
        applied,
        backends,
    })
}

fn manifest_matches(current: Result<Option<String>, AppError>, expected: &str) -> Result<bool, AppError> {
    let current = current?;
    Ok(current
        .as_deref()
        .is_some_and(|current| normalize_line_endings(current.as_bytes()) == normalize_line_endings(expected.as_bytes())))
}

fn promote_accepted_files(io: &dyn crate::UpdateIo, repo_root: &Path, manifest: &mut Manifest) -> Result<(), AppError> {
    for (path, deferred) in std::mem::take(&mut manifest.deferred_files) {
        // #[gamma::skip(try.propagate_to_unwrap, reason = "promotion_errors_stop_before_planning verifies deferred live-path resolution failures propagate before publication")]
        let resolved = crate::io::resolve_with_io(io, repo_root, &path)?;
        // #[gamma::skip(try.propagate_to_unwrap, reason = "promotion_errors_stop_before_planning verifies deferred live-file read failures propagate before publication")]
        let disk_checksum = io.read_file(&repo_root.join(&resolved))?.as_deref().map(checksum_str);
        if disk_checksum.as_deref() == Some(deferred.checksum.as_str()) {
            if path == resolved {
                manifest.files.insert(resolved, deferred.checksum);
            } else {
                manifest.files.entry(resolved).or_insert(deferred.checksum);
            }
        } else {
            if path == resolved {
                manifest.deferred_files.insert(resolved, deferred);
            } else if !manifest.files.contains_key(&resolved) {
                manifest.deferred_files.entry(resolved).or_insert(deferred);
            }
        }
    }
    Ok(())
}

/// Enforce the single-tool guard: refuse if the lock names a different tool
/// and `--force` was not passed.
///
/// # Errors
///
/// Returns a refusal error when `manifest.tool` is `Some` and differs from
/// `catalog.cli().subcommand` and `args.force` is `false`.
fn enforce_single_tool_guard(catalog: &Catalog, args: &Cli, manifest: &Manifest) -> Result<(), AppError> {
    let current = &catalog.cli().subcommand;
    if let Some(owner) = &manifest.tool
        && owner != current
        && !args.force
    {
        bail!(
            "this repository is managed by '{owner}' (per .anvil/manifest.toml); refusing to run '{current}'. \
             A repository must be managed by a single anvil-family tool. Run '{owner}' instead, \
             or re-run with --force to switch this repository to '{current}'."
        );
    }
    Ok(())
}

/// Build the full plan by iterating the catalog's artifacts.
///
/// Each artifact dispatches to the generic owned-file / managed-region
/// driver. Owned files carrying a backend `gate` are emitted only when that
/// backend is in the resolved set. Managed-region host selectors are expanded
/// against the discovered workspace (see [`push_region`]). Every path is
/// resolved to its on-disk casing so anvil follows whatever a repo already
/// uses (e.g. `justfile` vs `Justfile`).
/// Every `(host, region id)` this pass declares, resolved to the casing on
/// disk.
///
/// Computed before anything is planned, because the validity check each region
/// runs has to know which of the regions already in its host are on their way
/// out — and removals are not planned until every region has been visited.
fn live_region_keys(
    repo_root: &Path,
    workspace: &Workspace,
    catalog: &Catalog,
    hosts: &HostTextCache,
) -> Result<BTreeSet<(String, String)>, AppError> {
    let mut keys = BTreeSet::new();
    let mut identities = BTreeSet::new();
    for artifact in catalog.artifacts() {
        let Artifact::Region(spec) = artifact else {
            continue;
        };
        for host in region_host_paths(workspace, spec) {
            let host = hosts.resolve_path(repo_root, host)?;
            if !identities.insert((
                // #[gamma::skip(string.lower_to_upper, reason = "ASCII lower- and uppercase induce identical equality classes for this private case-insensitive deduplication key.", tag = "equivalent")]
                host.to_ascii_lowercase(),
                spec.id.as_str().to_owned(),
            )) {
                bail!("duplicate resolved region identity: {host} [{}]", spec.id);
            }
            keys.insert((host, spec.id.as_str().to_owned()));
        }
    }
    Ok(keys)
}

#[cfg(test)]
fn build_plan(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    backends: &[Backend],
    catalog: &Catalog,
) -> Result<Plan, AppError> {
    let mut hosts = HostTextCache::default();
    build_plan_with_hosts(repo_root, workspace, manifest, backends, catalog, &mut hosts)
}

fn build_plan_with_hosts(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    backends: &[Backend],
    catalog: &Catalog,
    hosts: &mut HostTextCache,
) -> Result<Plan, AppError> {
    let rendered_catalog = catalog.for_workspace(workspace);
    let catalog = &rendered_catalog;
    validate_expanded_section_ownership(workspace, backends, catalog)?;
    let mut plan = Plan::default();
    // Hosts already reported as unsafe to compose. Every region targeting one
    // hits the same fault, and four copies of one message is noise.
    let mut composed = ComposedHosts {
        live: live_region_keys(repo_root, workspace, catalog, hosts)?,
        ..ComposedHosts::default()
    };
    repair_structural_json_markers(repo_root, workspace, manifest, catalog, hosts, &mut plan)?;
    let recorded_json_scanner_hosts = recorded_json_scanner_hosts(repo_root, manifest, hosts)?;
    let (array_hosts, mut original_hosts) = array_host_inputs(repo_root, workspace, manifest, catalog, hosts)?;
    let json_scanner_hosts = json_scanner_hosts(&recorded_json_scanner_hosts, &array_hosts);
    for (host, array_host) in &array_hosts {
        for other in composed
            .live
            .iter()
            .map(|(host, _)| host)
            .chain(manifest.regions.keys().map(|key| &key.host))
        {
            let other = hosts.resolve_path(repo_root, other)?;
            if host != &other && host.eq_ignore_ascii_case(&other) {
                bail!("ambiguous casing for {} array host: {host} and {other}", array_host.format.name());
            }
        }
    }
    // Adoption, validation, and retirement must see the same repaired text.
    // Extra complete pairs retain their bodies as unmanaged settings.
    //
    // Only regions on their way out are repaired here. A live one is repaired
    // by `push_region_at` when it plans the region, with that region's declared
    // comment syntax.
    for (key, recorded_checksum) in &manifest.regions {
        let host = hosts.resolve_path(repo_root, &key.host)?;
        if !composed.live.contains(&(host.clone(), key.id.clone())) {
            // An unpaired result is left for the path that plans the region:
            // it refuses there, where the region's own id is being handled.
            let scanner = if manifest.json_array_paths.contains_key(key) || recorded_json_scanner_hosts.contains(&host) {
                HostScanner::Json
            } else {
                HostScanner::for_path(&host)
            };
            if scanner == HostScanner::Json
                && let Some(text) = hosts.get_or_read(repo_root, &host)?
                && let Err(error) = scanner.validate_marker_scan(&text)
            {
                let reason = error.to_string();
                refuse_region(&mut plan, host.clone(), &key.id, &reason, RefusalRemedy::IncompleteJsonScan);
                composed.states.insert(host, ComposedHostState::Unsafe(reason));
                continue;
            }
            let Some(syntax) = retirement_syntax_or_refuse(repo_root, &mut plan, hosts, &host, &key.id, recorded_checksum, scanner)? else {
                continue;
            };
            // #[gamma::skip(try.propagate_to_unwrap, reason = "The host is already cached, so repair performs no fallible IO at this call.", tag = "equivalent")]
            let _ = repair_host_markers(repo_root, &mut plan, hosts, &host, &key.id, syntax, scanner)?;
        }
    }

    for artifact in catalog.artifacts() {
        plan_catalog_artifact(
            repo_root,
            workspace,
            manifest,
            backends,
            catalog,
            artifact,
            &mut plan,
            hosts,
            &mut composed,
            &json_scanner_hosts,
        )?;
    }

    for file in compose_owned_file_sections(catalog, backends) {
        let path = hosts.resolve_path(repo_root, file.path)?;
        plan.push(plan_owned_file(repo_root, manifest, &path, &file.body, |path| {
            hosts.read_file(path)
        })?);
    }

    couple_generated_recipe_updates(repo_root, manifest, &mut plan, hosts)?;
    plan_removals_with_array_hosts(repo_root, manifest, &mut plan, hosts, &composed, &recorded_json_scanner_hosts)?;

    let mut retained_scanner_hosts: BTreeSet<String> = composed
        .live
        .iter()
        .map(|(host, _)| host)
        .filter(|host| json_scanner_hosts.contains(*host))
        .cloned()
        .collect();
    for key in manifest.regions.keys() {
        let resolved = hosts.resolve_path(repo_root, &key.host)?;
        if json_scanner_hosts.contains(&resolved) && !plan.region_tracking_removed(&key.host, &key.id) {
            retained_scanner_hosts.insert(key.host.clone());
        }
    }
    plan.set_json_scanner_hosts(retained_scanner_hosts);

    validate_array_plan(repo_root, &plan, hosts, &array_hosts, &mut original_hosts)?;
    validate_projected_json_placements(repo_root, manifest, &plan, hosts)?;
    plan_dependabot_exclusions(repo_root, backends, catalog, &mut plan, hosts)?;
    if composed
        .live
        .iter()
        .any(|(_, id)| id == WORKSPACE_SPELLOTRON_REGION_ID || id == SPELLOTRON_REGION_ID)
    {
        note_spelling_migration_leftovers(repo_root, &workspace.manifest_relpath, &mut plan, hosts)?;
    }

    Ok(plan)
}

fn couple_generated_recipe_updates(repo_root: &Path, manifest: &Manifest, plan: &mut Plan, hosts: &HostTextCache) -> Result<(), AppError> {
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "These paths define an unordered membership set; coupling decisions do not depend on their iteration order.")]
    let paths = [
        ".anvil/anvil.just",
        ".anvil/checks.just",
        ".anvil/groups.just",
        ".anvil/helpers.just",
        ".anvil/setup.just",
    ];
    plan.couple_owned_file_updates(&paths, |path| {
        let last_rendered = manifest
            .file_checksum(path)
            .expect("LeaveAlone owned files retain a manifest checksum");
        hosts.case_insensitive_file_with_checksum_exists(repo_root, &format!("{path}.anvil-proposed"), last_rendered)
    })
}

/// Reports cargo-spellcheck configuration that the Spellotron check no longer reads.
///
/// The files are repository-owned, so Anvil only explains what is left to migrate rather than
/// deleting them.
fn note_spelling_migration_leftovers(
    repo_root: &Path,
    workspace_manifest: &str,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
) -> Result<(), AppError> {
    if hosts.get_or_read(repo_root, "spellcheck.toml")?.is_some() {
        plan.note(
            "spellcheck.toml configures cargo-spellcheck, which anvil-spellcheck no longer runs. \
             Move any settings you still need into spellotron.toml, then delete spellcheck.toml.",
        );
    }
    if hosts.get_or_read(repo_root, ".spelling")?.is_some() {
        let spellotron = hosts.get_or_read(repo_root, "spellotron.toml")?;
        let manifest = hosts.get_or_read(repo_root, "Cargo.toml")?;
        let mut referenced = reads_word_file(spellotron.as_deref(), manifest.as_deref(), repo_root, ".spelling");
        for directory in Path::new(workspace_manifest)
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .filter(|directory| !directory.as_os_str().is_empty())
        {
            let config = hosts.get_or_read(repo_root, &directory.join("spellotron.toml").to_string_lossy())?;
            let manifest = hosts.get_or_read(repo_root, &directory.join("Cargo.toml").to_string_lossy())?;
            let word_file = format!("{}.spelling", "../".repeat(directory.components().count()));
            referenced |= reads_word_file(config.as_deref(), manifest.as_deref(), &repo_root.join(directory), &word_file);
        }
        if !referenced {
            plan.note(
                ".spelling is a cargo-spellcheck word list that no Spellotron configuration reads. \
                 Move its words into a word list named by `word-files` in spellotron.toml, then delete .spelling.",
            );
        }
    }
    Ok(())
}

/// Whether the `spellotron.toml` text or the `[workspace.metadata.spellotron]` and
/// `[package.metadata.spellotron]` tables of the root manifest text, both read from `repo_root`,
/// list `file` in a `vocabulary.word-files` setting, at the top level or in an override.
///
/// Entries resolve against `repo_root` the way Spellotron resolves them, so `./.spelling`,
/// `../<repo>/.spelling`, and the absolute path all name the same file, while an entry whose `..`
/// climbs out of the file system names nothing. A document that does not parse counts as listing
/// `file`, so a broken configuration is never told to drop a word list it might still use.
fn reads_word_file(spellotron: Option<&str>, manifest: Option<&str>, repo_root: &Path, file: &str) -> bool {
    fn lists(config: &dyn toml_edit::TableLike, names: &dyn Fn(&str) -> bool) -> bool {
        let vocabulary_lists = |table: &dyn toml_edit::TableLike| {
            table
                .get("vocabulary")
                .and_then(|vocabulary| vocabulary.get("word-files"))
                .and_then(toml_edit::Item::as_array)
                .is_some_and(|list| list.iter().filter_map(toml_edit::Value::as_str).any(names))
        };
        let overrides = config.get("overrides");
        vocabulary_lists(config)
            || overrides
                .and_then(toml_edit::Item::as_array_of_tables)
                .is_some_and(|tables| tables.iter().any(|table| vocabulary_lists(table)))
            || overrides.and_then(toml_edit::Item::as_array).is_some_and(|values| {
                values
                    .iter()
                    .filter_map(toml_edit::Value::as_inline_table)
                    .any(|table| vocabulary_lists(table))
            })
    }
    fn metadata_lists(document: &toml_edit::DocumentMut, section: &str, names: &dyn Fn(&str) -> bool) -> bool {
        document
            .get(section)
            .and_then(|section| section.get("metadata"))
            .and_then(|metadata| metadata.get("spellotron"))
            .and_then(toml_edit::Item::as_table_like)
            .is_some_and(|config| lists(config, names))
    }
    fn parsed(text: Option<&str>, lists: impl Fn(&toml_edit::DocumentMut) -> bool) -> bool {
        text.is_some_and(|text| text.parse::<toml_edit::DocumentMut>().map_or(true, |document| lists(&document)))
    }
    let wanted = resolved_path(repo_root, file);
    let names = |entry: &str| resolved_path(repo_root, entry) == wanted;
    parsed(spellotron, |document| lists(document.as_table(), &names))
        || parsed(manifest, |document| {
            metadata_lists(document, "workspace", &names) || metadata_lists(document, "package", &names)
        })
}

/// `entry` joined onto `base` and resolved lexically, the way Spellotron resolves configured
/// paths: `\` separates components on every platform, `\\?\C:` and `C:` name the same drive, and
/// the result is `None` when a `..` climbs above the root.
fn resolved_path(base: &Path, entry: &str) -> Option<PathBuf> {
    let base = base.to_string_lossy();
    let base = Path::new(base.strip_prefix(r"\\?\").unwrap_or(&base));
    let mut resolved = PathBuf::new();
    // #[gamma::skip(literal.char_to_nul, tag = "equivalent", reason = "Windows already separates components at `\\`, so the conversion is observable only on Unix, whose runs kill this mutant.")]
    for component in base.join(entry.replace('\\', "/")).components() {
        match component {
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            other => resolved.push(other),
        }
    }
    Some(resolved)
}

fn plan_dependabot_exclusions(
    repo_root: &Path,
    backends: &[Backend],
    catalog: &Catalog,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
) -> Result<(), AppError> {
    let paths = crate::dependabot::generated_action_paths(catalog, backends);
    if paths.is_empty() {
        return Ok(());
    }
    let mut retired_files = BTreeSet::new();
    let mut refused_region_hosts = BTreeSet::new();
    for item in plan.items() {
        match (&item.target, item.decision) {
            (Target::File { path }, Decision::Remove) => {
                retired_files.insert(hosts.resolve_path(repo_root, path)?);
            }
            (Target::Region { host, .. }, Decision::LeaveAlone) => {
                refused_region_hosts.insert(hosts.resolve_path(repo_root, host)?);
            }
            _ => {}
        }
    }
    let mut configurations = Vec::new();
    for path in [".github/dependabot.yml", ".github/dependabot.yaml"] {
        let path = hosts.resolve_path(repo_root, path)?;
        if retired_files.contains(&path) {
            continue;
        }
        if let Some(text) = hosts.get_or_read(repo_root, &path)? {
            configurations.push((path, text));
        }
    }
    if configurations.len() > 1 {
        plan.refusal(
            "Refused to add Dependabot exclusions: both .github/dependabot.yml and .github/dependabot.yaml exist. \
             Keep one configuration file and rerun cargo anvil; both files were left unchanged.",
        );
        return Ok(());
    }
    let Some((path, text)) = configurations.pop() else {
        return Ok(());
    };
    if refused_region_hosts.contains(&path) {
        return Ok(());
    }
    let resolved_paths = paths
        .iter()
        .map(|path| hosts.resolve_path(repo_root, path))
        .collect::<Result<Vec<_>, _>>()?;
    let paths: Vec<_> = resolved_paths.iter().map(String::as_str).collect();
    match crate::dependabot::update(&text, &paths) {
        Ok(Some(updated)) => {
            if catalog.artifacts().iter().any(|artifact| match artifact {
                Artifact::OwnedFile(spec) => spec.path.eq_ignore_ascii_case(&path),
                Artifact::OwnedFileSection(spec) => spec.path.eq_ignore_ascii_case(&path),
                Artifact::Region(spec) => matches!(&spec.host, HostSelector::Path(host) if host.eq_ignore_ascii_case(&path)),
            }) {
                plan.refusal(format!(
                    "Refused to patch {path}: the catalog already manages this Dependabot configuration. \
                     Add generated-file exclusions to its catalog source instead; the automatic patch was not applied."
                ));
                return Ok(());
            }
            hosts.set(&path, updated.clone());
            plan.push(PlanItem::patch_file(path, updated));
        }
        Ok(None) => {}
        Err(error) => plan.refusal(format!(
            "Refused to add generated-file exclusions to {path}: {error}. \
             Repair the configuration and rerun cargo anvil. The Dependabot file was left unchanged."
        )),
    }
    Ok(())
}

fn validate_projected_json_placements(
    repo_root: &Path,
    manifest: &Manifest,
    plan: &Plan,
    hosts: &mut HostTextCache,
) -> Result<(), AppError> {
    let projected = plan.projected_manifest(manifest);
    for (key, path) in &projected.json_array_paths {
        let host = hosts.resolve_path(repo_root, &key.host)?;
        let text = hosts.get_or_read(repo_root, &host)?.unwrap_or_default();
        crate::emit::json_array_region::validate_recorded_placement(&text, &key.id, path)
            .map_err(|refusal| json_array_plan_refusal(&host, &refusal))?;
    }
    Ok(())
}

fn repair_structural_json_markers(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    catalog: &Catalog,
    hosts: &mut HostTextCache,
    plan: &mut Plan,
) -> Result<(), AppError> {
    let mut regions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for artifact in catalog.artifacts() {
        if let Artifact::Region(spec) = artifact
            && catalog.json_array_path(spec).is_some()
        {
            for host in region_host_paths(workspace, spec) {
                regions
                    .entry(hosts.resolve_path(repo_root, host)?)
                    .or_default()
                    .insert(spec.id.as_str().to_owned());
            }
        }
    }
    for key in manifest.json_array_paths.keys() {
        regions
            .entry(hosts.resolve_path(repo_root, &key.host)?)
            .or_default()
            .insert(key.id.clone());
    }
    for (host, ids) in regions {
        let Some(mut text) = hosts.get_or_read(repo_root, &host)? else {
            continue;
        };
        let mut repaired_id = None;
        for id in ids {
            if let MarkerRepair::Repaired(repaired) = HostScanner::Json.repair(&text, &id, CommentSyntax::SlashSlash)
                && repaired != text
            {
                text = repaired;
                repaired_id.get_or_insert(id);
            }
        }
        if let Some(id) = repaired_id {
            hosts.set(&host, text.clone());
            plan.push(PlanItem::repair_region(host, id, text));
        }
    }
    Ok(())
}

fn validate_array_plan(
    repo_root: &Path,
    plan: &Plan,
    hosts: &mut HostTextCache,
    array_hosts: &ArrayHosts,
    original_hosts: &mut HashMap<String, String>,
) -> Result<(), AppError> {
    let mut active_json_region_ids: HashMap<String, BTreeSet<String>> = HashMap::new();
    for item in plan.items() {
        let Target::Region { host, id } = &item.target else {
            continue;
        };
        let host = hosts.resolve_path(repo_root, host)?;
        let Some(array_host) = array_hosts.get(&host) else {
            continue;
        };
        let current_json_spec = array_host.json_specs.get(id);
        let Some(after) = &item.spliced_host else {
            // #[gamma::skip(cond.always_true, reason = "an ordinary ID has no json_specs entry, so inserting it into the active set cannot cause any spec to be validated")]
            if current_json_spec.is_some() {
                active_json_region_ids.entry(host).or_default().insert(id.clone());
            }
            continue;
        };
        let before = original_hosts.get(&host).expect("array hosts were captured before planning");
        let adopted = (array_host.format == ArrayFormat::Toml)
            .then(|| {
                item.rendered.as_deref().and_then(|body| {
                    match crate::region::adopt_unmanaged_toml_tables_with_deletions(before, body, CommentSyntax::Hash) {
                        (crate::region::TomlAdoption::Adopted { text, .. }, deletions) => Some((text, deletions)),
                        _ => None,
                    }
                })
            })
            .flatten();
        if let Some((adopted, deletions)) = &adopted {
            #[cfg(test)]
            tests::ADOPTION_CHECKS.set(tests::ADOPTION_CHECKS.get() + 1);
            crate::emit::toml_array_region::validate_neighbor_deletions(before, adopted, &array_host.paths, deletions)
                .map_err(|refusal| toml_array_plan_refusal(&host, &refusal))?;
        }
        match array_host.format {
            ArrayFormat::Toml => {
                crate::emit::toml_array_region::validate_neighbor_splice(
                    adopted.as_ref().map_or(before.as_str(), |(text, _)| text),
                    after,
                    &array_host.paths,
                )
                .map_err(|refusal| toml_array_plan_refusal(&host, &refusal))?;
            }
            ArrayFormat::Json => {
                crate::emit::json_array_region::validate_neighbor_splice(before, after, &array_host.paths)
                    .map_err(|refusal| json_array_plan_refusal(&host, &refusal))?;
                if is_active_json_write(current_json_spec.is_some(), item.rendered.is_some()) {
                    active_json_region_ids.entry(host.clone()).or_default().insert(id.clone());
                }
                if let Some(active) = active_json_region_ids.get(&host) {
                    for spec in array_host
                        .json_specs
                        .values()
                        .filter(|spec| active.contains(spec.region.id.as_str()))
                    {
                        crate::emit::json_array_region::validate_required_entries(after, spec)
                            .map_err(|refusal| json_array_plan_refusal(&host, &refusal))?;
                    }
                }
            }
        }
        original_hosts.insert(host, after.clone());
    }
    for (host, array_host) in array_hosts {
        // #[gamma::skip(try.propagate_to_unwrap, reason = "array_host_inputs cached every array host before planning, so this lookup cannot perform new IO")]
        let final_text = hosts.get_or_read(repo_root, host)?.unwrap_or_default();
        for spec in array_host.json_specs.values() {
            crate::emit::json_array_region::validate_required_entries(&final_text, spec)
                .map_err(|refusal| json_array_plan_refusal(host, &refusal))?;
        }
    }
    Ok(())
}

fn is_active_json_write(has_json_spec: bool, has_rendered_body: bool) -> bool {
    has_json_spec && has_rendered_body
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads the complete planner state through one artifact dispatch"
)]
fn plan_catalog_artifact(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    backends: &[Backend],
    catalog: &Catalog,
    artifact: &Artifact,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &mut ComposedHosts,
    json_scanner_hosts: &BTreeSet<String>,
) -> Result<(), AppError> {
    match artifact {
        Artifact::OwnedFile(spec) => {
            if spec.gate.is_none_or(|gate| backends.contains(&gate)) {
                let path = hosts.resolve_path(repo_root, spec.path)?;
                plan.push(plan_owned_file(repo_root, manifest, &path, &spec.body, |path| {
                    hosts.read_file(path)
                })?);
            }
        }
        Artifact::Region(spec) => {
            if let Some(path) = catalog.json_array_path(spec) {
                let array = crate::JsonArrayRegionSpec {
                    region: spec.clone(),
                    path: path.to_vec(),
                };
                for host in region_host_paths(workspace, spec) {
                    let host = hosts.resolve_path(repo_root, host)?;
                    let current = hosts.get_or_read(repo_root, &host)?;
                    let item = crate::emit::json_array_region::plan_json_array_region(manifest, current.as_deref(), &host, &array)
                        .map_err(|refusal| json_array_plan_refusal(&host, &refusal))?;
                    if let Some(text) = &item.spliced_host {
                        hosts.set(&host, text.clone());
                    }
                    plan.push(item);
                }
            } else if let Some(path) = catalog.toml_array_path(spec) {
                let array = crate::catalog::TomlArrayRegionSpec {
                    region: spec.clone(),
                    path: path.to_vec(),
                };
                for host in region_host_paths(workspace, spec) {
                    let host = hosts.resolve_path(repo_root, host)?;
                    // #[gamma::skip(try.propagate_to_unwrap, reason = "array_host_inputs already cached this exact host; this lookup cannot perform new IO.", tag = "equivalent")]
                    let current = hosts.get_or_read(repo_root, &host)?;
                    let item = crate::emit::toml_array_region::plan_toml_array_region(manifest, current.as_deref(), &host, &array)
                        .map_err(|refusal| toml_array_plan_refusal(&host, &refusal))?;
                    if let Some(text) = &item.spliced_host {
                        hosts.set(&host, text.clone());
                    }
                    plan.push(item);
                }
            } else {
                push_region(repo_root, workspace, manifest, plan, hosts, composed, json_scanner_hosts, spec)?;
            }
        }
        Artifact::OwnedFileSection(_) => {}
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArrayFormat {
    Toml,
    Json,
}

impl ArrayFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Toml => "TOML",
            Self::Json => "JSON",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// One resolved host participating in structural array ownership checks.
///
/// `paths` combines selectors from live catalog declarations with selectors
/// recovered from historical on-disk regions, so retirement receives the same
/// delimiter and rebinding protection as introduction and updates. `format`
/// selects the parser and compatible marker syntax for the host.
struct ArrayHost {
    format: ArrayFormat,
    paths: Vec<Vec<String>>,
    json_specs: BTreeMap<String, crate::JsonArrayRegionSpec>,
}

/// Resolved repository paths mapped to their live-and-historical array state.
type ArrayHosts = std::collections::BTreeMap<String, ArrayHost>;

fn array_host_inputs(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    catalog: &Catalog,
    hosts: &mut HostTextCache,
) -> Result<(ArrayHosts, HashMap<String, String>), AppError> {
    let mut paths = ArrayHosts::new();
    for artifact in catalog.artifacts() {
        if let Artifact::Region(spec) = artifact {
            for (format, path) in
                // #[gamma::skip(collection.reverse_array, reason = "a region can have at most one structural format, so at most one of these alternatives is processed")]
                [
                    (ArrayFormat::Toml, catalog.toml_array_path(spec)),
                    (ArrayFormat::Json, catalog.json_array_path(spec)),
                ]
            {
                if let Some(path) = path {
                    for host in region_host_paths(workspace, spec) {
                        let host = hosts.resolve_path(repo_root, host)?;
                        let entry = paths.entry(host).or_insert_with(|| ArrayHost {
                            format,
                            paths: Vec::new(),
                            json_specs: BTreeMap::new(),
                        });
                        debug_assert_eq!(entry.format, format, "validated array specs for one host always share a format");
                        entry.paths.push(path.to_vec());
                        if format == ArrayFormat::Json {
                            entry.json_specs.insert(
                                spec.id.as_str().to_owned(),
                                crate::JsonArrayRegionSpec {
                                    region: spec.clone(),
                                    path: path.to_vec(),
                                },
                            );
                        }
                    }
                }
            }
        }
    }
    let mut candidates: std::collections::BTreeMap<String, ArrayFormat> =
        paths.iter().map(|(host, array)| (host.clone(), array.format)).collect();
    add_historical_array_inputs(repo_root, manifest, hosts, &mut paths, &mut candidates)?;
    let mut originals = HashMap::new();
    let live = live_region_keys(repo_root, workspace, catalog, hosts)?;
    let mut retiring = BTreeSet::new();
    for key in manifest.regions.keys() {
        let host = hosts.resolve_path(repo_root, &key.host)?;
        if !live.contains(&(host.clone(), key.id.clone())) {
            retiring.insert((host, key.id.clone()));
        }
    }
    for (host, format) in candidates {
        let text = hosts.get_or_read(repo_root, &host)?.unwrap_or_default();
        let discovered = match format {
            ArrayFormat::Toml => crate::emit::toml_array_region::existing_array_paths(&text),
            ArrayFormat::Json => crate::emit::json_array_region::existing_array_paths(&text),
        };
        match discovered {
            Ok(existing) if !existing.is_empty() || paths.contains_key(&host) => {
                match format {
                    ArrayFormat::Toml => crate::emit::toml_array_region::validated_regions(&text)
                        .map(|_| ())
                        .map_err(|refusal| toml_array_plan_refusal(&host, &refusal))?,
                    ArrayFormat::Json => crate::emit::json_array_region::validated_regions(&text)
                        .map(|_| ())
                        .map_err(|refusal| json_array_plan_refusal(&host, &refusal))?,
                }
                if format == ArrayFormat::Json {
                    for (key, path) in &manifest.json_array_paths {
                        let recorded_host = hosts.resolve_path(repo_root, &key.host)?;
                        if recorded_host.eq_ignore_ascii_case(&host) {
                            crate::emit::json_array_region::validate_recorded_placement(&text, &key.id, path)
                                .map_err(|refusal| json_array_plan_refusal(&host, &refusal))?;
                        }
                    }
                }
                paths
                    .entry(host.clone())
                    .or_insert_with(|| ArrayHost {
                        format,
                        paths: Vec::new(),
                        json_specs: BTreeMap::new(),
                    })
                    .paths
                    .extend(existing);
                originals.insert(host, text);
            }
            Err(refusal)
                if paths.contains_key(&host) || retiring.iter().any(|(retiring_host, _)| retiring_host.eq_ignore_ascii_case(&host)) =>
            {
                return Err(match format {
                    ArrayFormat::Toml => toml_array_plan_refusal(&host, &refusal),
                    ArrayFormat::Json => json_array_plan_refusal(&host, &refusal),
                });
            }
            _ => {}
        }
    }
    validate_array_host_overlaps(repo_root, workspace, manifest, catalog, hosts, &paths)?;
    Ok((paths, originals))
}

fn add_historical_array_inputs(
    repo_root: &Path,
    manifest: &Manifest,
    hosts: &HostTextCache,
    paths: &mut ArrayHosts,
    candidates: &mut std::collections::BTreeMap<String, ArrayFormat>,
) -> Result<(), AppError> {
    for key in manifest.regions.keys() {
        let format = if HostScanner::for_path(&key.host) == HostScanner::Toml {
            Some(ArrayFormat::Toml)
        } else if crate::emit::json_array_region::is_json_host(&key.host) && manifest.json_array_paths.contains_key(key) {
            Some(ArrayFormat::Json)
        } else {
            None
        };
        if let Some(format) = format {
            let host = hosts.resolve_path(repo_root, &key.host)?;
            candidates.insert(host.clone(), format);
            if let Some(path) = manifest.json_array_paths.get(key) {
                paths
                    .entry(host)
                    .or_insert_with(|| ArrayHost {
                        format,
                        paths: Vec::new(),
                        json_specs: BTreeMap::new(),
                    })
                    .paths
                    .push(path.clone());
            }
        }
    }
    Ok(())
}

fn recorded_json_scanner_hosts(repo_root: &Path, manifest: &Manifest, hosts: &HostTextCache) -> Result<BTreeSet<String>, AppError> {
    let mut scanner_hosts = BTreeSet::new();
    for host in &manifest.json_scanner_hosts {
        if crate::emit::json_array_region::is_json_host(host) {
            scanner_hosts.insert(hosts.resolve_path(repo_root, host)?);
        }
    }
    Ok(scanner_hosts)
}

fn json_scanner_hosts(recorded: &BTreeSet<String>, array_hosts: &ArrayHosts) -> BTreeSet<String> {
    recorded
        .iter()
        .cloned()
        .chain(
            array_hosts
                .iter()
                .filter(|(_, array_host)| array_host.format == ArrayFormat::Json)
                .map(|(host, _)| host.clone()),
        )
        .collect()
}

fn validate_array_host_overlaps(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    catalog: &Catalog,
    hosts: &HostTextCache,
    paths: &ArrayHosts,
) -> Result<(), AppError> {
    for artifact in catalog.artifacts() {
        if let Artifact::Region(spec) = artifact {
            for host in region_host_paths(workspace, spec) {
                let host = hosts.resolve_path(repo_root, host)?;
                if let Some(array_host) = paths.get(&host)
                    && spec.syntax
                        != match array_host.format {
                            ArrayFormat::Toml => CommentSyntax::Hash,
                            ArrayFormat::Json => CommentSyntax::SlashSlash,
                        }
                {
                    bail!(
                        "region '{}' has comment syntax incompatible with its {} array host: {host}",
                        spec.id,
                        array_host.format.name()
                    );
                }
            }
        }
        if let Artifact::OwnedFile(spec) = artifact {
            let path = hosts.resolve_path(repo_root, spec.path)?;
            if let Some((_, array_host)) = paths.iter().find(|(host, _)| host.eq_ignore_ascii_case(&path)) {
                bail!(
                    "a {} array host cannot also be an owned file: {}",
                    array_host.format.name(),
                    spec.path
                );
            }
        }
    }
    for file in manifest.files.keys() {
        let path = hosts.resolve_path(repo_root, file)?;
        if let Some((_, array_host)) = paths.iter().find(|(host, _)| host.eq_ignore_ascii_case(&path)) {
            bail!(
                "retire whole-file ownership separately before managing {} array entries: {file}",
                array_host.format.name()
            );
        }
    }
    Ok(())
}

fn validate_expanded_section_ownership(workspace: &Workspace, backends: &[Backend], catalog: &Catalog) -> Result<(), AppError> {
    let section_paths = catalog
        .artifacts()
        .iter()
        .filter_map(|artifact| match artifact {
            Artifact::OwnedFileSection(spec) if spec.gate.is_none_or(|gate| backends.contains(&gate)) => Some(spec.path),
            Artifact::OwnedFile(_) | Artifact::OwnedFileSection(_) | Artifact::Region(_) => None,
        })
        .collect::<BTreeSet<_>>();

    for artifact in catalog.artifacts() {
        let Artifact::Region(spec) = artifact else {
            continue;
        };
        for host in region_host_paths(workspace, spec) {
            if let Some(section_path) = section_paths.iter().find(|path| path.eq_ignore_ascii_case(host)) {
                bail!(
                    "owned-file sections composing '{section_path}' conflict with managed-region host '{host}' after workspace expansion"
                );
            }
        }
    }
    Ok(())
}

struct ComposedOwnedFile {
    path: &'static str,
    body: String,
}

fn compose_owned_file_sections(catalog: &Catalog, backends: &[Backend]) -> Vec<ComposedOwnedFile> {
    let mut positions = HashMap::<&'static str, usize>::new();
    let mut files = Vec::<ComposedOwnedFile>::new();

    for artifact in catalog.artifacts() {
        let Artifact::OwnedFileSection(spec) = artifact else {
            continue;
        };
        if spec.gate.is_some_and(|gate| !backends.contains(&gate)) {
            continue;
        }
        let index = *positions.entry(spec.path).or_insert_with(|| {
            files.push(ComposedOwnedFile {
                path: spec.path,
                body: String::new(),
            });
            files.len() - 1
        });
        // #[gamma::skip(collection.reverse_array, reason = "trim_matches treats this character array as a set; reversing CR and LF cannot change the trimmed body.", tag = "equivalent")]
        let body = spec.body.trim_matches(['\r', '\n']);
        if !files[index].body.is_empty() {
            files[index].body.push_str("\n\n");
        }
        files[index].body.push_str(body);
    }

    for file in &mut files {
        file.body.push('\n');
    }
    files
}

/// In-memory accumulator of host-file text, shared across every region
/// (and region removal) targeting the same host file within one planning
/// pass.
///
/// Several managed regions can target a single host file — for example the
/// `[advisories]`, `[licenses]`, `[bans]`, and `[sources]` sections of
/// `deny.toml`. Planning each region against the original on-disk text and
/// then writing each region's full spliced host back would make the last
/// write overwrite the others (and, for a brand-new file, lose every region
/// but the last). Instead, the first region to touch a host seeds the
/// cache from disk; every subsequent region splices against — and, when it
/// writes, updates — the accumulated in-memory text, so the composed
/// result preserves every region.
struct HostTextCache<'a> {
    texts: HashMap<String, Option<String>>,
    newlines: HashMap<String, &'static str>,
    resolve: fn(&Path, &str) -> Result<String, AppError>,
    read: fn(&Path) -> Result<Option<String>, AppError>,
    read_directory: fn(&Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError>,
    io: Option<&'a dyn crate::UpdateIo>,
}

impl Default for HostTextCache<'_> {
    fn default() -> Self {
        Self {
            texts: HashMap::new(),
            newlines: HashMap::new(),
            resolve: resolve_existing_case_insensitive,
            read: read_file_if_present,
            read_directory: crate::io::read_repository_directory,
            io: None,
        }
    }
}

impl HostTextCache<'_> {
    fn resolve_path(&self, root: &Path, path: &str) -> Result<String, AppError> {
        match self.io {
            Some(io) => crate::io::resolve_with_io(io, root, path),
            None => (self.resolve)(root, path),
        }
    }

    fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
        match self.io {
            Some(io) => io.read_file(path),
            None => (self.read)(path),
        }
    }

    fn read_directory(&self, path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
        match self.io {
            Some(io) => io.read_directory(path),
            None => (self.read_directory)(path),
        }
    }

    fn exact_file_entry_exists(&self, root: &Path, path: &str) -> Result<bool, AppError> {
        let path = Path::new(path);
        // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "an empty path has no file name and returns false before the fallback parent value is observed")]
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        let Some(name) = path.file_name() else {
            return Ok(false);
        };
        let parent = parent.to_string_lossy();
        let resolved_parent = self.resolve_path(root, &parent)?;
        let entries = self.read_directory(&root.join(&resolved_parent))?;
        Ok(entries.is_some_and(|entries| entries.iter().any(|entry| !entry.is_directory && entry.name == name)))
    }

    fn case_insensitive_file_with_checksum_exists(&self, root: &Path, path: &str, expected: &str) -> Result<bool, AppError> {
        let path = Path::new(path);
        // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "an empty path has no file name and returns false before the fallback parent value is observed")]
        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        let Some(name) = path.file_name() else {
            return Ok(false);
        };
        let parent = parent.to_string_lossy();
        let resolved_parent = self.resolve_path(root, &parent)?;
        let entries = self.read_directory(&root.join(&resolved_parent))?;
        let Some(entries) = entries else {
            return Ok(false);
        };
        let name = name.to_string_lossy();
        let mut read_error = None;
        for entry in entries
            .iter()
            .filter(|entry| !entry.is_directory && entry.name.eq_ignore_ascii_case(name.as_ref()))
        {
            match self.read_file(&root.join(&resolved_parent).join(&entry.name)) {
                Ok(Some(content)) if checksum_str(&content) == expected => return Ok(true),
                Ok(_) => {}
                Err(error) => {
                    if read_error.is_none() {
                        read_error = Some(error);
                    }
                }
            }
        }
        read_error.map_or(Ok(false), Err)
    }

    /// The current in-memory text for `host`, reading from disk on first
    /// access. `None` means the host file does not (yet) exist on disk and
    /// no in-memory write has created it.
    fn get_or_read(&mut self, repo_root: &Path, host: &str) -> Result<Option<String>, AppError> {
        if let Some(text) = self.texts.get(host) {
            return Ok(text.clone());
        }
        let text = self.read_file(&repo_root.join(host))?;
        self.newlines.insert(
            host.to_owned(),
            crate::region::text_newline(text.as_deref().unwrap_or(
                // #[gamma::skip(literal.str_to_xyzzy, tag = "timeout", reason = "timed out after 56 minutes in the 2026-09-26 campaign")]
                "",
            )),
        );
        self.texts.insert(host.to_owned(), text.clone());
        Ok(text)
    }

    /// Record the host text that results from splicing a region in or out
    /// in memory, so later regions targeting the same host compose on top
    /// of it. Only operations that change the host file on disk (`Write`,
    /// region `Remove`) update the cache; refusals leave its content untouched.
    fn set(&mut self, host: &str, text: String) {
        self.texts.insert(host.to_owned(), Some(text));
    }

    fn cached(&self, host: &str) -> Option<String> {
        self.texts
            .get(host)
            .expect("the host was read and cached by marker repair before reuse")
            .clone()
    }
}

/// The host paths one region spec targets in this workspace.
///
/// - [`HostSelector::Path`] — a single literal host.
/// - [`HostSelector::EachMemberManifest`] — one host per workspace member (no
///   hosts in a single-crate repo, which has no workspace members).
/// - [`HostSelector::WorkspaceCargoToml`] / [`HostSelector::SingleCrateCargoToml`]
///   — the root `Cargo.toml`, gated on whether it declares a `[workspace]`
///   table.
///
/// Shared with the live-key set [`build_plan`] computes up front, so the two
/// cannot drift: a region skipped here because the workspace has the other
/// shape must not be counted as live, or the pass would treat the region it is
/// about to retire as one that is staying.
fn region_host_paths<'a>(workspace: &'a Workspace, spec: &'a RegionSpec) -> Vec<&'a str> {
    match &spec.host {
        HostSelector::Path(path) => vec![path.as_str()],
        HostSelector::WorkspaceCargoToml => {
            if workspace.has_workspace_table {
                vec![workspace.manifest_relpath.as_str()]
            } else {
                Vec::new()
            }
        }
        HostSelector::SingleCrateCargoToml => {
            if workspace.has_workspace_table {
                Vec::new()
            } else {
                vec![workspace.manifest_relpath.as_str()]
            }
        }
        HostSelector::EachMemberManifest => workspace.members.iter().map(|member| member.manifest_relpath.as_str()).collect(),
    }
}

/// Dispatch one managed-region artifact into the plan, expanding its host
/// selector against the discovered workspace.
#[expect(clippy::too_many_arguments, reason = "threads planner state plus structural host classification")]
fn push_region(
    repo_root: &Path,
    workspace: &Workspace,
    manifest: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &mut ComposedHosts,
    json_scanner_hosts: &BTreeSet<String>,
    spec: &RegionSpec,
) -> Result<(), AppError> {
    for host in region_host_paths(workspace, spec) {
        let resolved = hosts.resolve_path(repo_root, host)?;
        let scanner = if json_scanner_hosts.contains(&resolved) {
            HostScanner::Json
        } else {
            HostScanner::for_path(&resolved)
        };
        if scanner == HostScanner::Json && spec.syntax != CommentSyntax::SlashSlash {
            refuse_region(
                plan,
                resolved,
                spec.id.as_str(),
                "this host retains JSON-aware marker scanning, so regions in it must use slash-slash comment markers",
                RefusalRemedy::SyntaxChange,
            );
        } else {
            push_region_at_with_scanner(repo_root, manifest, plan, hosts, composed, host, spec, scanner)?;
        }
    }
    Ok(())
}

/// Plan one managed region at a single host, resolving the host's on-disk
/// casing first.
///
/// The region is planned against the host's *accumulated* in-memory text
/// (see [`HostTextCache`]), so a region composes on top of any earlier
/// region already spliced into the same host this pass. When the decision
/// writes, the spliced result is fed back into the cache so the next
/// region targeting this host builds on it instead of re-reading the
/// original disk state.
#[cfg(test)]
fn push_region_at(
    repo_root: &Path,
    manifest: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &mut ComposedHosts,
    host: &str,
    spec: &RegionSpec,
) -> Result<(), AppError> {
    push_region_at_with_scanner(repo_root, manifest, plan, hosts, composed, host, spec, HostScanner::for_path(host))
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "threads explicit host scanning through the complete ordinary-region planning transaction"
)]
fn push_region_at_with_scanner(
    repo_root: &Path,
    manifest: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &mut ComposedHosts,
    host: &str,
    spec: &RegionSpec,
    scanner: HostScanner,
) -> Result<(), AppError> {
    let host = hosts.resolve_path(repo_root, host)?;
    let current = hosts.get_or_read(repo_root, &host)?;
    if let Some(text) = current.as_deref()
        && let Err(error) = scanner.validate_marker_scan(text)
    {
        if let Some(repaired) = repair_tracked_json_body_for_scan(manifest, &host, spec, scanner, text) {
            hosts.set(&host, repaired.clone());
            plan.push(PlanItem::repair_region(host.clone(), spec.id.as_str(), repaired));
        } else {
            refuse_region(plan, host, spec.id.as_str(), &error.to_string(), RefusalRemedy::IncompleteJsonScan);
            return Ok(());
        }
    }
    if refuse_region_syntax_change(
        plan,
        manifest,
        &host,
        spec,
        hosts.texts.get(&host).and_then(Option::as_deref),
        scanner,
    ) {
        return Ok(());
    }
    // #[gamma::skip(try.propagate_to_unwrap, reason = "The host is already cached, so repair performs no fallible IO at this call.", tag = "equivalent")]
    if !repair_or_refuse_with_scanner(repo_root, plan, hosts, &host, spec.id.as_str(), spec.syntax, false, scanner)? {
        return Ok(());
    }
    let composed_host = composed_host_spec(&host);
    if !settle_composed_host(repo_root, manifest, plan, hosts, composed, &host, spec)
        .expect("marker repair above cached the same host, so composed settlement cannot fail to read it")
    {
        return Ok(());
    }
    // #[gamma::skip(try.propagate_to_unwrap, reason = "successful marker repair already cached this exact host, including absent files; the repeated lookup cannot perform I/O or return Err")]
    let cached = hosts.get_or_read(repo_root, &host)?;
    let current = seed_justfile_scaffold_if_absent(hosts, &host, spec, cached);
    validate_composed_host_region(&host, spec, composed_host)?;
    let Some(placement) = region_placement_or_refuse(plan, &host, spec, composed_host, current.as_deref()) else {
        return Ok(());
    };
    let body = match if spec.syntax == CommentSyntax::Hash {
        delta_region_body(current.as_deref(), spec)
    } else {
        DeltaRegionBody::Managed
    } {
        DeltaRegionBody::Managed => spec.body.clone(),
        DeltaRegionBody::PreserveRepositoryKey => {
            plan.note(
                "The repository's .delta.toml already defines top-level `trip_wire_patterns`; \
                 the managed anvil-delta region was left empty. Remove the repository key to \
                 adopt the managed trip-wire list.",
            );
            String::new()
        }
        DeltaRegionBody::Malformed(reason) => {
            plan.refusal(format!(
                "Refused to manage .delta.toml [anvil-delta] because the existing host could not \
                 be safely inspected: {reason}. Other artifacts were still planned."
            ));
            plan.push(PlanItem::noop(
                Target::Region {
                    host,
                    id: spec.id.as_str().to_owned(),
                },
                Decision::LeaveAlone,
            ));
            return Ok(());
        }
    };
    let request = ManagedRegionRequest {
        host_relpath: &host,
        region_id: spec.id.as_str(),
        rendered_body: &body,
        syntax: spec.syntax,
        placement,
        newline: hosts.newlines.get(&host).copied(),
    };
    let item = match plan_managed_region_with_scanner(manifest, current.as_deref(), request, scanner) {
        Ok(item) => item,
        Err(refusal) => {
            let reason = refusal.reason.to_string();
            if legacy_lint_region_id(spec.id.as_str()).is_some_and(|legacy_id| {
                current
                    .as_deref()
                    .is_some_and(|text| matches!(find_region(text, legacy_id, spec.syntax), Ok(Some(_))))
            }) {
                composed.states.insert(host.clone(), ComposedHostState::Unsafe(reason.clone()));
                composed.reported.insert(host.clone());
            }
            let id = spec.id.as_str();
            refuse_region(plan, host, id, &reason, refusal.remedy);
            return Ok(());
        }
    };
    let item = if scanner == HostScanner::Json {
        item.with_json_scanner()
    } else {
        item
    };
    let retiring = current
        .as_deref()
        .map(|text| composed.retiring_regions(manifest, &host, text, spec.syntax))
        .unwrap_or_default();
    if item.decision == Decision::Write
        && let Some(refusal) = toml_introduction_refusal(current.as_deref(), request, &retiring)
    {
        let id = spec.id.as_str();
        refuse_region(plan, host, id, &refusal.reason, refusal.remedy);
        return Ok(());
    }
    // Fold actual writes into the accumulator so later regions compose.
    if item.decision == Decision::Write
        && let Some(spliced) = &item.spliced_host
    {
        hosts.set(&host, spliced.clone());
    }
    plan.push(item);
    Ok(())
}

fn seed_justfile_scaffold_if_absent(hosts: &mut HostTextCache, host: &str, spec: &RegionSpec, current: Option<String>) -> Option<String> {
    if current.is_some()
        || !host.eq_ignore_ascii_case(artifacts::justfile::JUSTFILE_PATH)
        || spec.id.as_str() != artifacts::justfile::JUSTFILE_REGION_ID
    {
        return current;
    }
    let scaffold = artifacts::justfile::scaffold().to_owned();
    hosts.set(host, scaffold.clone());
    Some(scaffold)
}

fn validate_composed_host_region(host: &str, spec: &RegionSpec, composed_host: Option<ComposedHost>) -> Result<(), AppError> {
    if let Some(declared) = composed_host
        && !declared.order.contains(&spec.id.as_str())
    {
        bail!(
            "region '{}' targets the composed host '{host}', whose region order is semantic, \
             but is not declared in that order. Add it to the host's `ComposedHost::order` \
             at the position it must occupy.",
            spec.id.as_str()
        );
    }
    Ok(())
}

fn repair_tracked_json_body_for_scan(
    manifest: &Manifest,
    host: &str,
    spec: &RegionSpec,
    scanner: HostScanner,
    text: &str,
) -> Option<String> {
    if scanner != HostScanner::Json {
        return None;
    }
    manifest.region_checksum(host, spec.id.as_str())?;
    crate::region::find_region(text, spec.id.as_str(), spec.syntax).ok().flatten()?;
    // #[gamma::skip(try.propagate_to_unwrap, reason = "find_region above proved an intact pair; upsert_region repeats that same lookup and then performs an infallible splice")]
    let repaired = crate::region::upsert_region(text, spec.id.as_str(), &spec.body, spec.syntax).ok()?;
    if repaired == text {
        return None;
    }
    scanner.find(&repaired, spec.id.as_str(), spec.syntax).ok().flatten()?;
    Some(repaired)
}

fn region_placement_or_refuse(
    plan: &mut Plan,
    host: &str,
    spec: &RegionSpec,
    composed_host: Option<ComposedHost>,
    current: Option<&str>,
) -> Option<RegionPlacement> {
    if let Some(declared) = composed_host {
        return Some(composed_placement(declared.order, declared.scaffold, spec.id.as_str(), current));
    }
    match region_placement(spec.id.as_str(), spec.syntax, current) {
        Ok(placement) => Some(placement),
        Err(reason) => {
            refuse_region(plan, host.to_owned(), spec.id.as_str(), &reason, RefusalRemedy::XmlPlacement);
            None
        }
    }
}

fn refuse_region_syntax_change(
    plan: &mut Plan,
    manifest: &Manifest,
    host: &str,
    spec: &RegionSpec,
    current: Option<&str>,
    scanner: HostScanner,
) -> bool {
    let Some(text) = current else {
        return false;
    };
    let current_checksum = checksum_str(&spec.body);
    let recorded_checksum = manifest.region_checksum(host, spec.id.as_str()).unwrap_or(&current_checksum);
    let other_syntaxes = match spec.syntax {
        CommentSyntax::Hash =>
        // #[gamma::skip(collection.reverse_array, reason = "These pure scanner alternatives are combined with any; their order cannot change the result.", tag = "equivalent")]
        {
            [CommentSyntax::SlashSlash, CommentSyntax::Xml]
        }
        CommentSyntax::SlashSlash =>
        // #[gamma::skip(collection.reverse_array, reason = "These pure scanner alternatives are combined with any; their order cannot change the result.", tag = "equivalent")]
        {
            [CommentSyntax::Hash, CommentSyntax::Xml]
        }
        CommentSyntax::Xml =>
        // #[gamma::skip(collection.reverse_array, reason = "These pure scanner alternatives are combined with any; their order cannot change the result.", tag = "equivalent")]
        {
            [CommentSyntax::Hash, CommentSyntax::SlashSlash]
        }
    };
    let has_conflicting_evidence = other_syntaxes.into_iter().any(|syntax| {
        // #[gamma::skip(logical.and_remove_left, reason = "For line scanners a raw marker already makes find return Some or Err, so this XML predicate is redundant in the surrounding disjunction.", tag = "equivalent")]
        let xml_line_scanner = syntax == CommentSyntax::Xml && scanner == HostScanner::Lines;
        !matches!(scanner.find(text, spec.id.as_str(), syntax), Ok(None))
            || (xml_line_scanner && xml_comment_scan_failed(text) && raw_marker_line_present(text, spec.id.as_str(), syntax))
    });
    if !has_conflicting_evidence {
        return false;
    }
    let existing = match infer_recorded_region_syntax(Some(text), scanner, host, spec.id.as_str(), recorded_checksum) {
        Ok(existing) => existing,
        Err(reason) => {
            refuse_region(
                plan,
                host.to_owned(),
                spec.id.as_str(),
                &reason.to_string(),
                RefusalRemedy::SyntaxChange,
            );
            return true;
        }
    };
    if existing == spec.syntax {
        return false;
    }
    let name = |syntax| match syntax {
        CommentSyntax::Hash => "hash",
        CommentSyntax::SlashSlash => "slash-slash",
        CommentSyntax::Xml => "XML",
    };
    let reason = format!(
        "existing marker lines use {} comments, but the catalog now declares {} comments. \
         Changing marker syntax in place is not supported because the manifest does not record the previous syntax",
        name(existing),
        name(spec.syntax)
    );
    refuse_region(plan, host.to_owned(), spec.id.as_str(), &reason, RefusalRemedy::SyntaxChange);
    true
}

/// Repair markers and classify a composed host once, before updating its bodies.
///
/// Split out of `push_region_at` because it answers a different question:
/// whether the file on disk is the shape a composed host must be, independent
/// of which region is being planned. Later regions targeting the same host see
/// text this pass has already spliced, which is partially composed by
/// construction, so the answer is computed once and cached.
fn prepare_composed_host(
    repo_root: &Path,
    manifest: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    declared: ComposedHost,
    host: &str,
) -> Result<ComposedHostState, AppError> {
    for id in declared.order {
        // Each region of a composed host refuses for itself when it is planned;
        // this pre-pass only performs the repairs that are safe.
        let _ = repair_host_markers(repo_root, plan, hosts, host, id, CommentSyntax::Hash, HostScanner::Toml)?;
    }
    let state = match hosts.get_or_read(repo_root, host)? {
        Some(text) => composed_host_state(declared.order, host, &text, manifest),
        // Nothing on disk. The scaffold becomes the base the first region
        // splices into, carrying the parts of the file that cannot live
        // inside a region -- the `# syntax=` parser directive above all. It
        // is written once and never reconciled; everything outside the
        // sentinels is the repository's from then on.
        None => ComposedHostState::SeedFromScaffold,
    };
    // Resolved through a case variant. Case-insensitive resolution is right
    // for an ordinary host, whose consumers open it by whatever name it
    // has, but a composed host is read by something that requires the
    // declared spelling: the container driver refuses any other, because
    // `BuildKit` derives the ignore file's name from the Dockerfile's and
    // there is no flag to point it elsewhere. Keeping the file up to date
    // would leave the two halves disagreeing about one on-disk state, with
    // the generator reporting the tree in sync while every recipe that uses
    // it exits 1. The generator is the component that just wrote the file,
    // so it is the one positioned to say so.
    //
    // A content state that already refuses keeps its own diagnosis: it
    // describes the deeper problem, and its recovery -- move the file
    // aside, restore the regions -- resolves the spelling along the way,
    // whereas renaming first would only surface the same refusal again.
    if host == declared.path || matches!(state, ComposedHostState::Unsafe(_)) {
        Ok(state)
    } else {
        Ok(ComposedHostState::Unsafe(format!(
            "it must be named exactly `{}`, and the recipes that consume it refuse any other \
             spelling, so anvil would be maintaining a file nothing can use. Rename it",
            declared.path
        )))
    }
}

/// Record that one region was refused: a diagnostic naming the host, and a
/// no-op so the plan still accounts for it.
///
/// The refusal is scoped to the region, not the run — every other artifact is
/// still planned, which is what makes refusing an acceptable answer rather than
/// a wall in front of onboarding.
fn refuse_region(plan: &mut Plan, host: String, id: &str, reason: &str, remedy: RefusalRemedy) {
    // Some reasons are whole sentences and some are a parser's error text, so
    // the sentence break is supplied only when the reason has not already
    // written one.
    let stop = if reason.trim_end().ends_with('.') { "" } else { "." };
    let remedy = refusal_guidance(remedy);
    plan.refusal(format!(
        "Refused to manage {host} [{id}]: {reason}{stop} This region was left unchanged; other regions in the same \
         file and other artifacts may still be updated. {remedy}"
    ));
    plan.push(PlanItem::noop(Target::Region { host, id: id.to_owned() }, Decision::LeaveAlone));
}

fn toml_array_plan_refusal(host: &str, refusal: &crate::emit::managed_region::ManagedRegionRefusal) -> AppError {
    structural_array_plan_refusal(ArrayFormat::Toml, host, refusal)
}

fn json_array_plan_refusal(host: &str, refusal: &crate::emit::managed_region::ManagedRegionRefusal) -> AppError {
    structural_array_plan_refusal(ArrayFormat::Json, host, refusal)
}

fn structural_array_plan_refusal(format: ArrayFormat, host: &str, refusal: &crate::emit::managed_region::ManagedRegionRefusal) -> AppError {
    let guidance = if format == ArrayFormat::Json && refusal.remedy == RefusalRemedy::HostAlreadyUnparsable {
        "This file does not parse as it stands, before this region is written, so no run can write it until the existing JSON is repaired."
    } else if refusal.remedy == RefusalRemedy::BetweenManagedRegions {
        "Reconcile the neighboring managed regions in the catalog before retrying; array hosts cannot depend on staged ownership migrations."
    } else {
        refusal_guidance(refusal.remedy)
    };
    let format = format.name();
    app_err!(
        "Refused {format} array host {host}: {}. No plan was produced; no files were changed. {guidance}",
        refusal.reason
    )
}

fn refusal_guidance(remedy: RefusalRemedy) -> &'static str {
    match remedy {
        RefusalRemedy::EnclosingOwnership
        | RefusalRemedy::ArrayDependency
        | RefusalRemedy::MisplacedArrayMarkers
        | RefusalRemedy::ArrayShape
        | RefusalRemedy::ArrayScaffold => {
            "Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported."
        }
        RefusalRemedy::HandWrittenTable => "Reconcile the hand-written table with the managed one before retrying.",
        RefusalRemedy::InvalidGeneratedToml => {
            "The generated region is invalid TOML even without repository content. Repair the catalog template \
             that renders this region before retrying."
        }
        RefusalRemedy::InvalidGeneratedJson => {
            "The generated region is invalid JSON even without repository content. Repair the catalog template \
             that renders this region before retrying."
        }
        RefusalRemedy::HostAlreadyUnparsable => {
            "This file does not parse as it stands, before this region is written, so no run can write it \
             until the existing TOML is repaired."
        }
        // Ordinary catalog growth reaches this while a table is moving between
        // two managed regions: the pass that writes one of them settles the
        // collision, and the next run writes the other. A catalog that
        // *exchanges* tables never settles, so the reader is told what a
        // repeat means rather than being left to re-run indefinitely.
        RefusalRemedy::BetweenManagedRegions => {
            "Both tables are declared by regions anvil manages, so nothing hand-written is involved. A table \
             moving between managed regions is applied over two runs; re-run to complete it. If the same \
             refusal repeats, the catalog is exchanging tables between two regions, which is not supported: \
             retire the region giving the table up first, then add the one taking it."
        }
        // Retirement is the one refusal that is not about a parse at all, so
        // the reason already carries the whole instruction. What it cannot say
        // is why anvil stopped rather than removing the region, or that
        // re-running changes nothing until someone acts.
        RefusalRemedy::EditedRetirement => {
            "The catalog no longer declares this region, so anvil would have removed it, but it carries \
             changes anvil did not write and discarding those is not its call. Retirement stays \
             incomplete, and this refusal repeats every run, until one of those is done."
        }
        // A live region whose body was edited. Nothing was parsed here either,
        // so the hand-written-table advice would send the reader looking for a
        // collision that does not exist.
        RefusalRemedy::EditedRegion => {
            "The body between the sentinels is anvil's to write, and it will not overwrite changes it did \
             not make. Settings that must survive belong outside the sentinels, where anvil never touches \
             them."
        }
        // The markers do not pair up, so nothing can be said about what lies
        // between them -- and anvil must not guess, because guessing wrong
        // duplicates a generated body and orphans the older copy.
        RefusalRemedy::MalformedMarkers => {
            "Without a matching pair of sentinels the boundary of the generated body cannot be established, \
             so anvil will not write this region rather than risk appending a second copy of it. Restore the \
             missing sentinel around the body anvil generated, or delete the stray one together with the \
             body it was meant to enclose."
        }
        RefusalRemedy::IncompleteJsonScan => {
            "Anvil could not repair this lexical error by restoring a tracked body between intact sentinels. \
             Close the unterminated string or block comment in repository-owned text, repair malformed markers, \
             or correct the generated template, then retry."
        }
        RefusalRemedy::RetirementInference => {
            "Identify the marker pair whose body matches the recorded generated content and remove only competing \
             marker lines while preserving their bodies. If XML tokenization failed, repair the repository-owned \
             XML first so anvil can inspect the complete host, then retry."
        }
        RefusalRemedy::SyntaxChange => {
            "Restore the catalog's previous comment syntax, or deliberately remove the old marker lines and \
             their generated body before retrying with the new syntax."
        }
        RefusalRemedy::XmlPlacement => {
            "Create or restore a well-formed XML host with its closing document-root element on its own line \
             so anvil can insert the managed region inside the root, then retry."
        }
    }
}

/// Bring a composed host's state up to date and report whether the region may
/// still be planned into it.
///
/// A host judged unsafe to compose is refused once, not once per region, and
/// every region targeting it becomes a no-op.
fn settle_composed_host(
    repo_root: &Path,
    manifest: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &mut ComposedHosts,
    host: &str,
    spec: &RegionSpec,
) -> Result<bool, AppError> {
    if let Some(declared) = composed_host_spec(host)
        && !composed.states.contains_key(host)
    {
        let state = prepare_composed_host(repo_root, manifest, plan, hosts, declared, host)?;
        if matches!(state, ComposedHostState::SeedFromScaffold) {
            hosts.set(host, declared.scaffold.to_owned());
        }
        composed.states.insert(host.to_owned(), state);
    }
    let Some(ComposedHostState::Unsafe(reason)) = composed.states.get(host) else {
        return Ok(true);
    };
    if composed.reported.insert(host.to_owned()) {
        plan.refusal(format!(
            "Refused to manage {host}: {reason}. Only marker cleanup, if needed, was written to it, and other \
             artifacts were still planned."
        ));
    }
    plan.push(PlanItem::noop(
        Target::Region {
            host: host.to_owned(),
            id: spec.id.as_str().to_owned(),
        },
        Decision::LeaveAlone,
    ));
    Ok(false)
}

/// Repair a region's markers and, when they cannot be paired, refuse it.
///
/// Returns whether planning may continue. Refusing is the whole point: with
/// one sentinel missing, a body anvil generated is still sitting in the file
/// with no provable end, and treating it as absent makes the writer append the
/// template beside it — two copies of the same content, only one of them
/// tracked.
#[cfg(test)]
fn repair_or_refuse(
    repo_root: &Path,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    host: &str,
    id: &str,
    syntax: CommentSyntax,
    retiring: bool,
) -> Result<bool, AppError> {
    repair_or_refuse_with_scanner(repo_root, plan, hosts, host, id, syntax, retiring, HostScanner::for_path(host))
}

#[expect(
    clippy::too_many_arguments,
    reason = "keeps explicit marker-repair context at the retirement boundary"
)]
fn repair_or_refuse_with_scanner(
    repo_root: &Path,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    host: &str,
    id: &str,
    syntax: CommentSyntax,
    retiring: bool,
    scanner: HostScanner,
) -> Result<bool, AppError> {
    if repair_host_markers(repo_root, plan, hosts, host, id, syntax, scanner)? != MarkerRepair::Unpaired {
        return Ok(true);
    }
    let reason = if retiring {
        "this retired managed region has marker lines that do not form a matching pair, so the span to remove cannot be established"
    } else {
        "this region's marker lines do not form a matching pair, so the boundary of any body anvil already generated cannot be established"
    };
    let host = host.to_owned();
    refuse_region(plan, host, id, reason, RefusalRemedy::MalformedMarkers);
    Ok(false)
}

/// Persist cheap marker repairs independently of adopting or updating the body.
///
/// Reports whether the region's markers can be worked with at all. Unpaired
/// markers are left exactly as found: see [`repair_markers`] for why removing
/// them is the corrupting answer.
fn repair_host_markers(
    repo_root: &Path,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    host: &str,
    id: &str,
    syntax: CommentSyntax,
    scanner: HostScanner,
) -> Result<MarkerRepair, AppError> {
    let Some(text) = hosts.get_or_read(repo_root, host)? else {
        return Ok(MarkerRepair::Repaired(String::new()));
    };
    let outcome = scanner.repair(&text, id, syntax);
    if let MarkerRepair::Repaired(repaired) = &outcome
        && repaired != &text
    {
        hosts.set(host, repaired.clone());
        plan.push(PlanItem::repair_region(host, id, repaired.clone()));
    }
    Ok(outcome)
}

/// Where a region belongs inside a composed host whose order is semantic.
///
/// An existing region is updated where it is found, so this only decides where
/// an *absent* one lands — which matters whenever anvil adds a region to a
/// release. Appending it at end-of-file, the default for every other host,
/// would put it after regions it must precede: a newly added base-image
/// argument would land below the `FROM` that consumes it. Without this, adding
/// a region would either corrupt or (with the composition check) refuse every
/// file that already exists.
fn composed_placement(order: &[&str], scaffold: &str, id: &str, text: Option<&str>) -> RegionPlacement {
    let Some(text) = text else {
        return RegionPlacement::End;
    };
    if matches!(find_region(text, id, CommentSyntax::Hash), Ok(Some(_))) {
        // Present: `upsert_region` replaces it where it is, and the offset is
        // never consulted.
        return RegionPlacement::End;
    }
    let Some(position) = order.iter().position(|candidate| *candidate == id) else {
        return RegionPlacement::End;
    };
    let (predecessors, _) = order.split_at(position);
    // The nearest declared predecessor that is actually in the file. Anything
    // after it and before the next present region is the gap this region opens.
    for earlier in predecessors.iter().rev() {
        if let Ok(Some(region)) = find_region(text, earlier, CommentSyntax::Hash) {
            return RegionPlacement::At(region.end_line.end);
        }
    }
    // Nothing precedes it, so it goes to the top -- but below the scaffold's
    // first line, which for a Dockerfile is the `# syntax=` parser directive
    // that BuildKit honors only as the very first line.
    //
    // Matched a line at a time rather than as one prefix. A whole-scaffold
    // comparison fails on any later divergence -- a CRLF working tree, or a
    // scaffold that has since grown a line -- and the fallback is byte 0, which
    // puts the region *above* the very line the branch exists to protect. The
    // first line is the one that must not be preceded, so it is the one matched.
    let opening = scaffold.lines().next().unwrap_or_default();
    // A parser directive is `# key=value`, and the value may legitimately differ
    // from the scaffold's -- a repository on a newer frontend carries
    // `# syntax=docker/dockerfile:1.7`. Match on the key and splice after the
    // whole line the file actually carries: equality would push the region above
    // an upgraded directive, and a bare prefix match would cut the file's own
    // line in half.
    let first_line_end = text.find('\n').unwrap_or(text.len());
    // #[gamma::skip(literal.char_to_nul, tag = "timeout", reason = "a NUL line terminator prevents malformed marker recovery from reaching a stable boundary within the campaign budget")]
    let first_line = text[..first_line_end].trim_end_matches('\r');
    let key = opening.split_once('=').map(|(key, _)| key);
    // #[gamma::skip(logical.and_remove_left, reason = "an empty opening can only match an empty first line, yielding offset zero either way; split_once proves opening starts with its returned key")]
    let carries_directive =
        !opening.is_empty() && (first_line == opening || key.is_some_and(|key| opening.starts_with(key) && first_line.starts_with(key)));
    RegionPlacement::At(if carries_directive { first_line.len() } else { 0 })
}

fn region_placement(region_id: &str, syntax: CommentSyntax, current: Option<&str>) -> Result<RegionPlacement, String> {
    if syntax == CommentSyntax::Hash && region_id == DELTA_REGION_ID {
        return Ok(RegionPlacement::Start);
    }
    if syntax == CommentSyntax::Hash
        && let Some(placement) = lint_region_placement(region_id, current).or_else(|| metadata_region_placement(region_id, current))
    {
        return Ok(placement);
    }
    if syntax == CommentSyntax::Xml {
        let text = current.ok_or_else(|| {
            "the XML host does not exist, so its document root and a safe insertion point cannot be established".to_owned()
        })?;
        let root = xml_document_root(text)?;
        if let Some(region) = find_region(text, region_id, syntax).ok().flatten() {
            let root = root.ok_or_else(|| "the XML document element is self-closing, so it cannot contain a managed region".to_owned())?;
            if !region_is_inside_xml_root(region.start_line.start, region.end_line.end, root) {
                return Err("the existing XML managed region is outside the document root".to_owned());
            }
            return Ok(RegionPlacement::End);
        }
        let root = root.ok_or_else(|| "the XML document element is self-closing, so it cannot contain a managed region".to_owned())?;
        let offset = root.closing_line_start.ok_or_else(|| {
            "the XML host has no complete-line closing root element, so a safe insertion point cannot be established".to_owned()
        })?;
        return Ok(RegionPlacement::At(offset));
    }
    Ok(RegionPlacement::End)
}

fn region_is_inside_xml_root(start: usize, end: usize, root: crate::region::XmlRootBounds) -> bool {
    start >= root.opening_end && end <= root.closing_start
}

/// The composed-host declaration for a host, when it has one.
///
/// Most region hosts are files the repository already has (`Cargo.toml`,
/// `deny.toml`) or files whose first region can be appended to nothing, and
/// whose regions are order-independent, such as TOML tables and line sets.
/// Those are not registered, and their regions append at end-of-file.
///
/// The comparison ignores case because the caller has already replaced the
/// canonical path with the host's real on-disk name. A repository that spelled
/// the host differently would otherwise miss this lookup entirely, and with it
/// every guard below: its regions would be appended at end-of-file, under the
/// content they have to precede.
fn composed_host_spec(host_relpath: &str) -> Option<ComposedHost> {
    artifacts::composed_hosts()
        .into_iter()
        .find(|host| host_relpath.eq_ignore_ascii_case(host.path))
}

/// What a composed host's current content allows anvil to do with it.
enum ComposedHostState {
    /// Carries every region anvil owns, in the declared order. Update in place.
    Composable,
    /// Either absent, or a byte-identical render of a version that owned this
    /// path as a whole file. Every byte of it is anvil's, so the scaffold
    /// replaces it and the regions rebuild the file.
    SeedFromScaffold,
    /// Anvil cannot reach a valid file from here without either destroying
    /// repository content or writing something that will not build.
    Unsafe(String),
}

/// Per-host bookkeeping for composed hosts, for the length of one pass.
#[derive(Default)]
struct ComposedHosts {
    /// Classification per host, computed once from its on-disk state. Later
    /// regions targeting the same host see text this pass has already spliced,
    /// which is partially composed by construction — re-classifying that would
    /// refuse the file halfway through writing it.
    states: HashMap<String, ComposedHostState>,
    /// Hosts whose refusal has already been reported, so one fault produces one
    /// diagnostic rather than one per region.
    reported: BTreeSet<String>,
    /// Every `(host, region id)` this pass declares. A managed region found in
    /// a host that is absent from this set is an orphan: the pass may be about
    /// to remove it, in which case the tables it declares must not be held
    /// against the region being written.
    live: BTreeSet<(String, String)>,
}

impl ComposedHosts {
    /// The managed regions of `host_text` this pass will actually remove.
    ///
    /// A region is retiring only if the catalog no longer declares it *and* the
    /// removal decision is to remove it: a customized orphan is kept, stays in
    /// the file, and so still owns the tables it declares. Getting that wrong
    /// in either direction is a real fault — treating a kept orphan as gone
    /// writes a duplicate header, and treating a removed one as staying refuses
    /// a migration that is about to become valid.
    fn retiring_regions(&self, manifest: &Manifest, host_relpath: &str, host_text: &str, syntax: CommentSyntax) -> BTreeSet<String> {
        HostScanner::for_path(host_relpath)
            .ids(host_text, syntax)
            .into_iter()
            .filter(|id| !self.live.contains(&(host_relpath.to_owned(), id.clone())))
            .filter(|id| {
                let Some(last) = manifest.region_checksum(host_relpath, id) else {
                    // Never recorded, so anvil does not own it and will not
                    // remove it, whatever the sentinels say.
                    //
                    // The lookup tolerates a case-only difference in the host:
                    // `host_relpath` is the file's real on-disk name and the
                    // lock carries whatever casing it was written under, so an
                    // exact comparison would call a recorded region unowned
                    // after a case-only rename. It would then stay visible to
                    // the parser while `plan_removals` — which does resolve the
                    // casing — removes it in this same plan, and the
                    // replacement declaring the same table would be refused as
                    // a duplicate of a region that is on its way out.
                    return false;
                };
                let region = HostScanner::for_path(host_relpath).find(host_text, id, syntax).ok().flatten();
                region.is_some_and(|region| region.is_empty() || checksum_str(region.body_str()) == *last)
            })
            .collect()
    }
}

/// Classify a composed host before anything is written to it.
///
/// A Dockerfile is the first managed-region host where the file is only valid
/// in one arrangement, so the states an ordinary region host can ignore all
/// matter here. Each rejected case is one anvil could "handle" by splicing
/// regions in anyway, and each would produce a file that is silently wrong:
/// `upsert_region` appends a missing region at end-of-file, which is the right
/// answer only when the file is already the composed shape.
fn composed_host_state(order: &[&str], host_relpath: &str, text: &str, manifest: &Manifest) -> ComposedHostState {
    // A malformed sentinel is its own diagnosis. Folding it in with "absent"
    // would report a broken region as a missing one, sending the reader looking
    // for content that is in fact right there with a mismatched marker.
    let mut malformed: Option<String> = None;
    let present: Vec<(&str, usize)> = order
        .iter()
        .filter_map(|id| match find_region(text, id, CommentSyntax::Hash) {
            Ok(Some(region)) => Some((*id, region.start_line.start)),
            Ok(None) => None,
            Err(err) => {
                malformed.get_or_insert_with(|| format!("its '{id}' region cannot be read: {err}"));
                None
            }
        })
        .collect();
    if let Some(reason) = malformed {
        return ComposedHostState::Unsafe(reason);
    }

    if present.is_empty() {
        // Nothing of anvil's is in the file. Either it is a whole-file render
        // anvil produced -- safe to replace, because every byte of it came from
        // anvil -- or it is content anvil has never owned.
        //
        // The checksum comparison is the whole safety property: without it, a
        // repository that edited such a file would have that edit silently
        // destroyed. Appending the regions instead is not a kinder answer,
        // because everything already in the file would then sit above `FROM`.
        return match manifest.file_checksum(host_relpath) {
            Some(recorded) if recorded == checksum_str(text) => ComposedHostState::SeedFromScaffold,
            Some(_) => ComposedHostState::Unsafe(
                "it was edited after anvil last wrote it, and anvil composes the file from managed \
                 regions rather than owning it whole. Move the edits you want to keep into the \
                 gaps of a freshly generated file, or delete it and re-run to have one written"
                    .to_owned(),
            ),
            // A composed host is recorded in `regions` and never in `files`, so
            // "no file entry" is not the same as "anvil has never seen this".
            // It is also every composed file that has lost its regions -- a
            // merge resolved the other way, a revert, a checkout of an older
            // commit -- and for those the lock still holds the provenance. The
            // two cases have opposite recoveries, and telling someone to delete
            // a file anvil rendered would throw away the gap content the
            // message elsewhere tells them to preserve.
            None if manifest.has_region_host(host_relpath) => ComposedHostState::Unsafe(
                "anvil composes it from managed regions and the lock still records them, but none \
                 of them is in the file: they were dropped by a merge, a revert or an edit. \
                 Restore the file from version control to recover the regions and your own content \
                 around them together"
                    .to_owned(),
            ),
            None => ComposedHostState::Unsafe(
                "it exists but anvil has never owned it, so there is nowhere to splice the managed \
                 regions that would not put your content above `FROM`. Delete it and re-run to have \
                 a composed file written, then move your instructions into the gaps"
                    .to_owned(),
            ),
        };
    }

    // A file carrying some regions but not all is what every adopter has the
    // first time anvil adds one to the set -- a normal upgrade, not damage.
    // `composed_placement` inserts each missing region at its declared position
    // rather than at end-of-file, so the result stays ordered and the gap
    // content is untouched. Refusing here would make every future region
    // addition mean "delete your file".
    //
    // The same regions, in the order the file carries them. Comparing the two
    // sequences rather than adjacent offsets keeps the check free of an
    // ordering operator whose boundary cannot be exercised: two distinct
    // regions can never share a start offset, so `<` and `<=` over positions
    // would be indistinguishable by any test.
    let mut by_position = present.clone();
    by_position.sort_by_key(|&(_, start)| start);
    match present
        .iter()
        .zip(by_position.iter())
        .find(|(expected, found)| expected.0 != found.0)
    {
        None => ComposedHostState::Composable,
        Some((expected, found)) => ComposedHostState::Unsafe(format!(
            "region '{}' appears before '{}', but must follow it. Restore the documented order and \
             re-run",
            found.0, expected.0
        )),
    }
}

enum DeltaRegionBody {
    Managed,
    PreserveRepositoryKey,
    Malformed(String),
}

fn delta_region_body(host_text: Option<&str>, spec: &RegionSpec) -> DeltaRegionBody {
    if spec.id.as_str() != DELTA_REGION_ID {
        return DeltaRegionBody::Managed;
    }
    let Some(host_text) = host_text else {
        return DeltaRegionBody::Managed;
    };
    let without_region = match remove_region(host_text, spec.id.as_str(), spec.syntax) {
        Ok(without_region) => without_region,
        Err(error) => return DeltaRegionBody::Malformed(format!("managed-region markers are malformed: {error}")),
    };
    let document = match without_region.parse::<toml_edit::DocumentMut>() {
        Ok(document) => document,
        Err(error) => {
            return DeltaRegionBody::Malformed(format!("invalid TOML: {error}"));
        }
    };
    if document.as_table().contains_key("trip_wire_patterns") {
        DeltaRegionBody::PreserveRepositoryKey
    } else {
        DeltaRegionBody::Managed
    }
}

/// Scan the previous manifest for entries that the active plan items
/// don't cover. For each, classify as `Remove` (user untouched since the
/// last render, or the file is already gone — the manifest entry is
/// purged and the disk delete is a no-op when absent). Edited owned files
/// transfer ownership; edited managed regions refuse and retain tracking.
///
/// This is what removes orphaned cloud-workflow artifacts, dropped catalog entries,
/// disabled-backend files, and any other previously-tracked item that
/// is no longer in scope.
#[expect(
    clippy::question_mark,
    clippy::too_many_lines,
    reason = "keeps file and region retirement decisions in one ordered pass, with an explicit native-error branch for mutation classification"
)]
fn plan_removals_with_array_hosts(
    repo_root: &Path,
    previous: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &ComposedHosts,
    json_scanner_hosts: &BTreeSet<String>,
) -> Result<(), AppError> {
    let live_files = live_files(plan);
    let live_regions: BTreeSet<(String, String)> = plan
        .items()
        .iter()
        // Marker-only writes do not make a retired catalog entry live again.
        .filter(|item| item.decision != Decision::Write || item.rendered_checksum.is_some())
        .filter_map(|i| match &i.target {
            Target::Region { host, id } => Some((host.clone(), id.clone())),
            Target::File { .. } => None,
        })
        .collect();
    let live_region_hosts: BTreeSet<String> = live_regions.iter().map(|(host, _)| host.clone()).collect();

    for (path, last) in &previous.files {
        // The lock carries the casing the path had when the entry was written,
        // while every live plan item carries either that resolved casing or a
        // canonical path for a missing file being regenerated. Compare both
        // resolved and case-insensitive identities so a case-only rename, even
        // when the renamed file was then deleted, cannot queue removal of the
        // artifact this pass writes.
        let resolved = hosts.resolve_path(repo_root, path)?;
        if live_files.contains(&resolved) {
            if &resolved != path {
                retain_case_renamed_file_checksum(previous, plan, path, &resolved, last);
                plan.push(PlanItem::orphaned_kept(Target::File { path: path.clone() }));
            }
            continue;
        }
        if let Some(alias) = live_files
            .iter()
            .find(|live| live.eq_ignore_ascii_case(path) && plan.file_was_missing(live))
            && alias != path
        {
            let exact_entry_exists = match hosts.exact_file_entry_exists(repo_root, &resolved) {
                Ok(exists) => exists,
                // #[gamma::skip(result.err_to_ok, tag = "native-boundary", reason = "this requires an injected directory-enumeration failure; read_directory_and_late_lock_failures_stop_before_publication verifies the error and zero-mutation outcome")]
                Err(error) => return Err(error),
            };
            if !exact_entry_exists {
                retain_missing_case_renamed_file_checksum(previous, plan, alias, last);
                plan.push(PlanItem::orphaned_kept(Target::File { path: path.clone() }));
                continue;
            }
        }
        if plan.recipe_set_is_held() {
            let folded = path.to_ascii_lowercase();
            if folded.starts_with(".anvil/container/")
                || folded.starts_with(".anvil/")
                    && Path::new(&folded)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("just"))
            {
                continue;
            }
        }
        // A path that is no longer an owned file but *is* the host of a live
        // managed region has not been retired -- it has changed ownership
        // model. Deleting it here would erase what the region writes planned
        // for the same pass just produced, and the user content around them
        // with it. Drop the stale manifest entry and leave the file alone; the
        // region entries describe what anvil owns inside it.
        //
        // Unless the host was *refused*, in which case anvil declined to touch
        // it and the lock entry is the provenance the next run reclassifies
        // from. Dropping it would make a file anvil rendered look like one it
        // has never owned, flip the diagnostic to the wrong wording, and
        // destroy the clean recovery -- reverting the edit -- that the refusal
        // message tells the reader to use. "Nothing was written to it" has to
        // be true of the lock as well as the file.
        if live_region_hosts.contains(&resolved) {
            if !matches!(composed.states.get(&resolved), Some(ComposedHostState::Unsafe(_))) {
                plan.push(PlanItem::orphaned_kept(Target::File { path: path.clone() }));
            }
            continue;
        }
        // Read under the resolved casing: a lock entry recorded before a
        // case-only rename would otherwise find nothing on disk, classify a
        // file that is still present as `AlreadyGone`, and delete it.
        let disk = hosts.read_file(&repo_root.join(&resolved))?;
        let disk_checksum = disk.as_deref().map(checksum_str);
        match decide_removal(last, disk_checksum.as_deref()) {
            // A file still matching its last render is safe to delete; an
            // `AlreadyGone` file is removed too -- there is nothing on disk,
            // so `remove_file`'s NotFound-idempotent apply is a no-op, while
            // the summary accurately reports a removal (purging the stale
            // manifest entry) instead of a misleading "customized orphan"
            // transfer.
            RemovalDecision::Remove | RemovalDecision::AlreadyGone => plan.push(PlanItem::remove_file(path.clone())),
            // User customized the file since the last render: leave it in
            // place and drop the manifest entry to transfer ownership.
            RemovalDecision::OrphanedKept => {
                plan.push(PlanItem::orphaned_kept(Target::File { path: path.clone() }));
            }
        }
    }

    for (key, last) in &previous.regions {
        if live_regions.contains(&(key.host.clone(), key.id.clone())) {
            continue;
        }
        // A lock key records the casing its host had when the entry was
        // written; a live key records the casing the write path resolved from
        // disk this pass. A case-only rename of the host therefore makes every
        // one of its regions look orphaned at the very moment the pass has
        // rewritten all of them under the new name -- and for a composed host
        // that is the whole file, so removing them would strip this pass's own
        // writes and leave a Dockerfile with no `FROM`. The regions are still
        // there under a key the manifest already carries, so the honest answer
        // is to transfer ownership to the new key and touch nothing on disk.
        //
        // No `resolved_host != key.host` guard: the `continue` above has
        // already established that the recorded key is not live, so when the
        // resolution changes nothing this lookup repeats it and fails.
        let resolved_host = hosts.resolve_path(repo_root, &key.host)?;
        // A refused host was not opened, and "nothing was written to it" has to
        // be true of the lock as well as the file -- the same invariant the
        // owned-file loop above keeps. A lock entry naming a region the catalog
        // does not declare would otherwise reach `remove_region` below, so the
        // run would splice a block out of the very file whose refusal says it
        // was left alone, and purge the provenance the next run reclassifies
        // from. Unreachable while every declared id is live; a region rename or
        // retirement is what exposes it.
        if matches!(composed.states.get(&resolved_host), Some(ComposedHostState::Unsafe(_))) {
            continue;
        }
        if plan.recipe_set_is_held() && resolved_host.eq_ignore_ascii_case(".anvil/container/Dockerfile") {
            continue;
        }
        if live_regions.contains(&(resolved_host.clone(), key.id.clone())) {
            if !plan.region_has_checksum_update(&resolved_host, &key.id) {
                let mut retained = PlanItem::insync(
                    Target::Region {
                        host: resolved_host.clone(),
                        id: key.id.clone(),
                    },
                    last.clone(),
                );
                if let Some(path) = previous.json_array_paths.get(key) {
                    retained = retained.with_json_array_path(path.clone());
                } else if json_scanner_hosts.contains(&resolved_host) {
                    retained = retained.with_json_scanner();
                }
                plan.push(retained);
            }
            if let Some(path) = previous.json_array_paths.get(key) {
                plan.retain_json_array_path(resolved_host.clone(), key.id.clone(), path.clone());
            }
            plan.push(PlanItem::orphaned_kept(Target::Region {
                host: key.host.clone(),
                id: key.id.clone(),
            }));
            continue;
        }
        let scanner = if previous.json_array_paths.contains_key(key) || json_scanner_hosts.contains(&resolved_host) {
            HostScanner::Json
        } else {
            HostScanner::for_path(&resolved_host)
        };
        let Some(syntax) = retirement_syntax_or_refuse(repo_root, plan, hosts, &resolved_host, &key.id, last, scanner)? else {
            continue;
        };
        // #[gamma::skip(try.propagate_to_unwrap, reason = "The host is already cached, so repair performs no fallible IO at this call.", tag = "equivalent")]
        if !repair_or_refuse_with_scanner(repo_root, plan, hosts, &resolved_host, &key.id, syntax, true, scanner)? {
            // The lock entry survives with the region, so the next run still
            // knows it is anvil's to retire once the boundary is repaired.
            continue;
        }
        if let Some(host_text) = hosts.cached(&resolved_host) {
            let region = scanner
                .find(&host_text, &key.id, syntax)
                .expect("repair_or_refuse above established that this host has well-formed region markers");
            let body_checksum = region.as_ref().map(|r| checksum_str(r.body_str()));
            let decision = if region.as_ref().is_some_and(crate::region::Region::is_empty) {
                RemovalDecision::Remove
            } else {
                decide_removal(last, body_checksum.as_deref())
            };
            match decision {
                RemovalDecision::Remove => {
                    // Splice against — and update — the accumulated host text
                    // so a removal composes with the writes already planned
                    // for this host this pass instead of clobbering them
                    // (their item is applied earlier; this one, later). The
                    // cache is keyed by the resolved spelling, which is what
                    // the writes used; reading under the recorded spelling
                    // would miss it and splice into the pre-pass text.
                    let spliced = scanner
                        .remove(&host_text, &key.id, syntax)
                        .expect("the region markers were validated by repair_or_refuse above");
                    hosts.set(&resolved_host, spliced.clone());
                    plan.push(PlanItem::remove_region(key.host.clone(), key.id.clone(), spliced));
                }

                RemovalDecision::OrphanedKept => {
                    // Named by the spelling on disk, not the one the lock
                    // recorded: this refusal says a file was left alone, so it has
                    // to name the file that is actually there. A case-only rename
                    // is exactly where the two diverge.
                    let refusal_host = resolved_host.clone();
                    refuse_region(
                        plan,
                        refusal_host,
                        &key.id,
                        // #[gamma::skip(literal.str_to_xyzzy, tag = "timeout", reason = "changes only the terminal refusal text after retirement has already stopped; the subprocess exhausts its budget before a distinct verdict")]
                        "this retired managed region contains edits. Restore its last generated body, empty it, or remove it to complete retirement",
                        RefusalRemedy::EditedRetirement,
                    );
                }
                RemovalDecision::AlreadyGone => {
                    plan.push(PlanItem::orphaned_kept(Target::Region {
                        host: key.host.clone(),
                        id: key.id.clone(),
                    }));
                }
            }
        } else {
            // Host file is gone entirely; just drop the manifest
            // entry. Emit OrphanedKept (no-op apply) so the plan
            // can record the transfer of ownership consistently.
            plan.push(PlanItem::orphaned_kept(Target::Region {
                host: key.host.clone(),
                id: key.id.clone(),
            }));
        }
    }

    Ok(())
}

fn retain_case_renamed_file_checksum(previous: &Manifest, plan: &mut Plan, previous_path: &str, live_path: &str, previous_checksum: &str) {
    if previous_path != live_path {
        let has_checksum_update = plan.file_has_checksum_update(live_path);
        let ordinary_leave_alone = plan.file_is_ordinary_leave_alone(live_path);
        plan.retain_deferred_file(
            live_path.to_owned(),
            (!has_checksum_update && !ordinary_leave_alone)
                .then(|| previous.deferred_file(previous_path).cloned())
                .flatten(),
        );
        if !previous.files.contains_key(live_path) && !has_checksum_update {
            plan.push_case_renamed_checksum_transfer(live_path.to_owned(), previous_checksum.to_owned());
        }
    }
}

fn retain_missing_case_renamed_file_checksum(previous: &Manifest, plan: &mut Plan, live_path: &str, previous_checksum: &str) {
    if !previous.files.contains_key(live_path) && !plan.file_has_checksum_update(live_path) {
        plan.push_case_renamed_checksum_transfer(live_path.to_owned(), previous_checksum.to_owned());
    }
}

#[cfg(test)]
fn plan_removals(
    repo_root: &Path,
    previous: &Manifest,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    composed: &ComposedHosts,
) -> Result<(), AppError> {
    plan_removals_with_array_hosts(repo_root, previous, plan, hosts, composed, &BTreeSet::new())
}

/// Infer the marker syntax of a retired region from current host evidence.
///
/// Manifest schema 1 records the body checksum but not marker syntax. A unique
/// checksum match proves ownership; otherwise all complete and malformed marker
/// evidence must identify one syntax. Ambiguous or incomplete XML scans refuse
/// rather than being treated as historical fact or proof that the region is
/// absent.
fn retirement_syntax_or_refuse(
    repo_root: &Path,
    plan: &mut Plan,
    hosts: &mut HostTextCache,
    host: &str,
    id: &str,
    recorded_checksum: &str,
    scanner: HostScanner,
) -> Result<Option<CommentSyntax>, AppError> {
    let text = hosts.get_or_read(repo_root, host)?;
    match infer_recorded_region_syntax(text.as_deref(), scanner, host, id, recorded_checksum) {
        Ok(syntax) => Ok(Some(syntax)),
        Err(reason) => {
            refuse_region(plan, host.to_owned(), id, &reason.to_string(), RefusalRemedy::RetirementInference);
            Ok(None)
        }
    }
}

#[cfg(test)]
fn recorded_region_syntax(
    repo_root: &Path,
    hosts: &mut HostTextCache,
    host: &str,
    id: &str,
    recorded_checksum: &str,
) -> Result<CommentSyntax, AppError> {
    let text = hosts.get_or_read(repo_root, host)?;
    infer_recorded_region_syntax(text.as_deref(), HostScanner::for_path(host), host, id, recorded_checksum)
}

fn infer_recorded_region_syntax(
    text: Option<&str>,
    scanner: HostScanner,
    host: &str,
    id: &str,
    recorded_checksum: &str,
) -> Result<CommentSyntax, AppError> {
    let Some(text) = text else {
        return Ok(CommentSyntax::Hash);
    };
    let syntaxes =
    // #[gamma::skip(collection.reverse_array, reason = "All syntax matches are counted; their order changes neither uniqueness nor the ambiguity error.", tag = "equivalent")]
    [CommentSyntax::Hash, CommentSyntax::SlashSlash, CommentSyntax::Xml];
    let xml_scan_failed = scanner == HostScanner::Lines && xml_comment_scan_failed(text);
    if xml_scan_failed && raw_marker_line_present(text, id, CommentSyntax::Xml) {
        bail!(
            "managed region '{id}' in '{host}' has XML marker-shaped lines after an XML tokenization failure, so absence cannot be proven"
        );
    }
    let mut checksum_match = None;
    let mut checksum_matches = 0usize;
    let mut evidence = None;
    let mut evidence_count = 0;

    for syntax in syntaxes {
        let found = scanner.find(text, id, syntax);
        if let Ok(Some(region)) = &found
            && checksum_str(region.body_str()) == recorded_checksum
        {
            checksum_matches += 1;
            checksum_match = Some(syntax);
        }
        let incomplete_xml_evidence = match syntax {
            CommentSyntax::Xml => xml_scan_failed && raw_marker_line_present(text, id, syntax),
            CommentSyntax::Hash | CommentSyntax::SlashSlash => false,
        };
        let has_evidence =
        // #[gamma::skip(logical.or_remove_right, reason = "An XML scan failure with a raw marker returns before this loop, so this evidence flag is false here.", tag = "equivalent")]
        !matches!(found, Ok(None)) || incomplete_xml_evidence;
        if has_evidence {
            evidence_count += 1;
            evidence = Some(syntax);
        }
    }

    match checksum_matches {
        1 => {
            return Ok(checksum_match.expect("checksum_matches == 1 guarantees one recorded syntax"));
        }
        2.. => {
            bail!("managed region '{id}' in '{host}' has multiple marker syntaxes whose bodies match the recorded checksum");
        }
        0 => {}
    }
    if evidence_count == 1 {
        return Ok(evidence.expect("one marker-evidence syntax was recorded"));
    }
    if evidence_count == 0 {
        Ok(CommentSyntax::Hash)
    } else {
        bail!("managed region '{id}' in '{host}' has ambiguous marker lines in multiple comment syntaxes")
    }
}

fn live_files(plan: &Plan) -> BTreeSet<String> {
    plan.items()
        .iter()
        .filter_map(|item| match &item.target {
            Target::File { path } => Some(path.clone()),
            Target::Region { .. } => None,
        })
        .collect()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::anvil::artifacts::region;
    use crate::manifest::RegionKey;
    use crate::{CliMeta, RegionId, TomlArrayRegionSpec};

    fn scripted_proposal_entries(path: &Path) -> Option<Vec<crate::RepositoryEntry>> {
        if path.as_os_str().is_empty() {
            Some(vec![crate::RepositoryEntry {
                name: ".anvil".into(),
                is_directory: true,
            }])
        } else if path == Path::new(".anvil") {
            Some(vec![
                crate::RepositoryEntry {
                    name: "checks.just".into(),
                    is_directory: false,
                },
                crate::RepositoryEntry {
                    name: "CHECKS.just.anvil-proposed".into(),
                    is_directory: false,
                },
                crate::RepositoryEntry {
                    name: "CheckS.just.anvil-proposed".into(),
                    is_directory: false,
                },
                crate::RepositoryEntry {
                    name: "cHeCkS.just.anvil-proposed".into(),
                    is_directory: false,
                },
                crate::RepositoryEntry {
                    name: "checks.just.anvil-proposed".into(),
                    is_directory: false,
                },
            ])
        } else {
            None
        }
    }

    fn scripted_read(path: &Path) -> Result<Option<String>, AppError> {
        match path.file_name().and_then(|name| name.to_str()) {
            Some("checks.just") => Ok(Some("checks\n".to_owned())),
            Some("checks.just.anvil-proposed") => Ok(Some("current\n".to_owned())),
            Some(_) => Err(app_err!("scripted proposal read failure")),
            _ => Ok(None),
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the injectable file-reader callback used by HostTextCache"
    )]
    fn scripted_stale_read(path: &Path) -> Result<Option<String>, AppError> {
        match path.file_name().and_then(|name| name.to_str()) {
            Some("checks.just") => Ok(Some("checks\n".to_owned())),
            Some(_) => Ok(Some("stale\n".to_owned())),
            _ => Ok(None),
        }
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the injectable directory-reader callback used by HostTextCache"
    )]
    fn scripted_read_directory(path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
        Ok(scripted_proposal_entries(path))
    }

    struct OrderedProposalIo;

    impl crate::UpdateIo for OrderedProposalIo {
        fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
            match path.file_name().and_then(|name| name.to_str()) {
                Some("checks.just") => Ok(Some("checks\n".to_owned())),
                Some("checks.just.anvil-proposed") => Ok(Some("current\n".to_owned())),
                Some("cHeCkS.just.anvil-proposed") => Ok(Some("stale\n".to_owned())),
                Some(_) => Err(app_err!("scripted proposal read failure")),
                _ => Ok(None),
            }
        }

        fn read_directory(&self, path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
            Ok(scripted_proposal_entries(path))
        }

        fn write_file(&mut self, _: &Path, _: &str) -> Result<(), AppError> {
            unreachable!("read-only test I/O")
        }

        fn remove_file(&mut self, _: &Path) -> std::io::Result<()> {
            unreachable!("read-only test I/O")
        }
    }

    struct CaseDistinctProposalIo;

    impl crate::UpdateIo for CaseDistinctProposalIo {
        fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
            Ok(match path.file_name().and_then(|name| name.to_str()) {
                Some("Checks.just") => Some("customized\n".to_owned()),
                _ => None,
            })
        }

        fn read_directory(&self, path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
            Ok(if path.as_os_str().is_empty() {
                Some(vec![crate::RepositoryEntry {
                    name: ".anvil".into(),
                    is_directory: true,
                }])
            } else if path == Path::new(".anvil") {
                Some(vec![crate::RepositoryEntry {
                    name: "Checks.just".into(),
                    is_directory: false,
                }])
            } else {
                None
            })
        }

        fn write_file(&mut self, _: &Path, _: &str) -> Result<(), AppError> {
            unreachable!("read-only test I/O")
        }

        fn remove_file(&mut self, _: &Path) -> std::io::Result<()> {
            unreachable!("read-only test I/O")
        }
    }

    struct ErrorProposalIo;

    impl crate::UpdateIo for ErrorProposalIo {
        fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
            Err(app_err!("failed to read {}", path.display()))
        }

        fn read_directory(&self, path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
            Ok(if path.as_os_str().is_empty() {
                Some(vec![crate::RepositoryEntry {
                    name: ".anvil".into(),
                    is_directory: true,
                }])
            } else if path == Path::new(".anvil") {
                Some(vec![
                    crate::RepositoryEntry {
                        name: "CHECKS.just.anvil-proposed".into(),
                        is_directory: false,
                    },
                    crate::RepositoryEntry {
                        name: "Checks.just.anvil-proposed".into(),
                        is_directory: false,
                    },
                ])
            } else {
                None
            })
        }

        fn write_file(&mut self, _: &Path, _: &str) -> Result<(), AppError> {
            unreachable!("read-only test I/O")
        }

        fn remove_file(&mut self, _: &Path) -> std::io::Result<()> {
            unreachable!("read-only test I/O")
        }
    }

    struct FilteredProposalIo;

    impl crate::UpdateIo for FilteredProposalIo {
        fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
            Ok(match path.file_name().and_then(|name| name.to_str()) {
                Some("other.just.anvil-proposed" | "checks.just.anvil-proposed") => Some("current\n".to_owned()),
                Some("Checks.just.anvil-proposed") => Some("stale\n".to_owned()),
                _ => None,
            })
        }

        fn read_directory(&self, path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
            Ok(if path.as_os_str().is_empty() {
                Some(vec![crate::RepositoryEntry {
                    name: ".anvil".into(),
                    is_directory: true,
                }])
            } else if path == Path::new(".anvil") {
                Some(vec![
                    crate::RepositoryEntry {
                        name: "other.just.anvil-proposed".into(),
                        is_directory: false,
                    },
                    crate::RepositoryEntry {
                        name: "checks.just.anvil-proposed".into(),
                        is_directory: true,
                    },
                    crate::RepositoryEntry {
                        name: "Checks.just.anvil-proposed".into(),
                        is_directory: false,
                    },
                ])
            } else {
                None
            })
        }

        fn write_file(&mut self, _: &Path, _: &str) -> Result<(), AppError> {
            unreachable!("read-only test I/O")
        }

        fn remove_file(&mut self, _: &Path) -> std::io::Result<()> {
            unreachable!("read-only test I/O")
        }
    }

    #[test]
    fn accepted_file_promotion_distinguishes_exact_and_still_pending_content() {
        let mut exact = Manifest::default();
        exact.deferred_files.insert(
            ".anvil/checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("checks\n"),
                blocks_set: false,
            },
        );
        promote_accepted_files(&OrderedProposalIo, Path::new(""), &mut exact).unwrap();
        let checks_checksum = checksum_str("checks\n");
        assert_eq!(
            exact.files.get(".anvil/checks.just").map(String::as_str),
            Some(checks_checksum.as_str())
        );

        let mut accepted_alias = Manifest::default();
        accepted_alias.deferred_files.insert(
            ".anvil/Checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("checks\n"),
                blocks_set: false,
            },
        );
        promote_accepted_files(&OrderedProposalIo, Path::new(""), &mut accepted_alias).unwrap();
        assert_eq!(
            accepted_alias.files.get(".anvil/checks.just").map(String::as_str),
            Some(checks_checksum.as_str())
        );
        assert!(accepted_alias.deferred_files.is_empty());

        let mut pending = Manifest::default();
        pending.deferred_files.insert(
            ".anvil/checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("current\n"),
                blocks_set: true,
            },
        );
        promote_accepted_files(&OrderedProposalIo, Path::new(""), &mut pending).unwrap();
        assert!(pending.files.is_empty());
        assert!(pending.deferred_files.contains_key(".anvil/checks.just"));

        let mut aliased = Manifest::default();
        aliased.files.insert(".anvil/checks.just".into(), "owned-lowercase".into());
        aliased.deferred_files.insert(
            ".anvil/Checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("checks\n"),
                blocks_set: true,
            },
        );
        promote_accepted_files(&OrderedProposalIo, Path::new(""), &mut aliased).unwrap();
        assert_eq!(aliased.files.get(".anvil/checks.just").map(String::as_str), Some("owned-lowercase"));
        assert!(aliased.deferred_files.is_empty());

        let mut pending_alias = Manifest::default();
        pending_alias.deferred_files.insert(
            ".anvil/Checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("current\n"),
                blocks_set: true,
            },
        );
        promote_accepted_files(&OrderedProposalIo, Path::new(""), &mut pending_alias).unwrap();
        assert!(pending_alias.deferred_files.contains_key(".anvil/checks.just"));
        assert!(!pending_alias.deferred_files.contains_key(".anvil/Checks.just"));
    }

    #[test]
    fn pending_alias_promotion_preserves_exact_and_tracked_destinations() {
        let upper_state = crate::manifest::DeferredFile {
            checksum: checksum_str("upper proposal\n"),
            blocks_set: true,
        };
        let mut case_distinct = Manifest::default();
        case_distinct
            .deferred_files
            .insert(".anvil/Checks.just".into(), upper_state.clone());
        case_distinct.deferred_files.insert(
            ".anvil/checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("lower proposal\n"),
                blocks_set: true,
            },
        );
        promote_accepted_files(&CaseDistinctProposalIo, Path::new(""), &mut case_distinct).unwrap();
        assert_eq!(case_distinct.deferred_files.get(".anvil/Checks.just"), Some(&upper_state));
        assert_eq!(case_distinct.deferred_files.len(), 1);

        let mut tracked_destination = Manifest::default();
        tracked_destination.files.insert(".anvil/Checks.just".into(), "owned-upper".into());
        tracked_destination.deferred_files.insert(
            ".anvil/checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("lower proposal\n"),
                blocks_set: true,
            },
        );
        promote_accepted_files(&CaseDistinctProposalIo, Path::new(""), &mut tracked_destination).unwrap();
        assert_eq!(
            tracked_destination.files.get(".anvil/Checks.just").map(String::as_str),
            Some("owned-upper")
        );
        assert!(tracked_destination.deferred_files.is_empty());

        let exact_state = crate::manifest::DeferredFile {
            checksum: checksum_str("exact proposal\n"),
            blocks_set: true,
        };
        let mut exact_wins = Manifest::default();
        exact_wins.deferred_files.insert(
            ".anvil/CHECKS.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("alias proposal\n"),
                blocks_set: true,
            },
        );
        exact_wins.deferred_files.insert(".anvil/checks.just".into(), exact_state.clone());
        promote_accepted_files(&OrderedProposalIo, Path::new(""), &mut exact_wins).unwrap();
        assert_eq!(exact_wins.deferred_files.get(".anvil/checks.just"), Some(&exact_state));
        assert_eq!(exact_wins.deferred_files.len(), 1);
    }

    #[test]
    fn accepted_file_promotion_propagates_io_errors() {
        let mut manifest = Manifest::default();
        manifest.deferred_files.insert(
            ".anvil/checks.just".into(),
            crate::manifest::DeferredFile {
                checksum: checksum_str("current\n"),
                blocks_set: true,
            },
        );

        let error = promote_accepted_files(&ErrorProposalIo, Path::new(""), &mut manifest).unwrap_err();

        assert!(error.to_string().contains("failed to read"), "{error}");
    }

    fn scripted_directory_error(_: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
        Err(app_err!("scripted directory failure"))
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one table-driven fixture covers every file-entry helper branch")]
    fn zz_host_cache_file_entry_helpers_use_scripted_io() {
        let io = OrderedProposalIo;
        let hosts = HostTextCache {
            io: Some(&io),
            ..HostTextCache::default()
        };
        assert!(!hosts.exact_file_entry_exists(Path::new(""), "").unwrap());
        assert!(hosts.exact_file_entry_exists(Path::new(""), ".anvil/checks.just").unwrap());
        assert!(
            !hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), "", "unused")
                .unwrap()
        );
        assert!(
            !hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), "missing/proposal", "unused")
                .unwrap()
        );
        assert!(
            hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), ".anvil/Checks.just.anvil-proposed", &checksum_str("current\n"),)
                .unwrap()
        );

        let hosts = HostTextCache {
            resolve: |_, path| Ok(path.to_owned()),
            read: scripted_read,
            read_directory: scripted_read_directory,
            ..HostTextCache::default()
        };
        assert!(hosts.exact_file_entry_exists(Path::new(""), ".anvil/checks.just").unwrap());

        let hosts = HostTextCache {
            resolve: |_, path| Ok(path.to_owned()),
            read: scripted_stale_read,
            read_directory: scripted_read_directory,
            ..HostTextCache::default()
        };
        assert!(
            !hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), ".anvil/Checks.just.anvil-proposed", &checksum_str("current\n"),)
                .unwrap()
        );

        let io = ErrorProposalIo;
        let hosts = HostTextCache {
            io: Some(&io),
            ..HostTextCache::default()
        };
        let error = hosts
            .case_insensitive_file_with_checksum_exists(Path::new(""), ".anvil/checks.just.anvil-proposed", &checksum_str("current\n"))
            .unwrap_err();
        assert!(error.to_string().contains("CHECKS.just.anvil-proposed"), "{error}");

        let io = FilteredProposalIo;
        let hosts = HostTextCache {
            io: Some(&io),
            ..HostTextCache::default()
        };
        assert!(
            !hosts
                .exact_file_entry_exists(Path::new(""), ".anvil/checks.just.anvil-proposed")
                .unwrap()
        );
        assert!(
            !hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), ".anvil/checks.just.anvil-proposed", &checksum_str("current\n"),)
                .unwrap()
        );

        let hosts = HostTextCache {
            resolve: |_, _| Err(app_err!("scripted resolution failure")),
            read_directory: scripted_read_directory,
            ..HostTextCache::default()
        };
        assert_eq!(
            hosts
                .exact_file_entry_exists(Path::new(""), ".anvil/checks.just")
                .unwrap_err()
                .to_string(),
            "scripted resolution failure"
        );
        assert_eq!(
            hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), ".anvil/checks.just.anvil-proposed", &checksum_str("current\n"),)
                .unwrap_err()
                .to_string(),
            "scripted resolution failure"
        );

        let hosts = HostTextCache {
            resolve: |_, path| Ok(path.to_owned()),
            read_directory: scripted_directory_error,
            ..HostTextCache::default()
        };
        assert_eq!(
            hosts
                .exact_file_entry_exists(Path::new(""), ".anvil/checks.just")
                .unwrap_err()
                .to_string(),
            "scripted directory failure"
        );
        assert_eq!(
            hosts
                .case_insensitive_file_with_checksum_exists(Path::new(""), ".anvil/checks.just.anvil-proposed", &checksum_str("current\n"),)
                .unwrap_err()
                .to_string(),
            "scripted directory failure"
        );
    }

    #[test]
    fn zz_retain_case_renamed_checksum_requires_all_transfer_conditions() {
        let mut previous = Manifest::default();
        previous.set_file("Live", "old-sum");
        previous.deferred_files.insert(
            "Live".into(),
            crate::manifest::DeferredFile {
                checksum: "deferred-sum".into(),
                blocks_set: false,
            },
        );
        previous.deferred_files.insert(
            "other".into(),
            crate::manifest::DeferredFile {
                checksum: "other-deferred".into(),
                blocks_set: true,
            },
        );

        let mut plan = Plan::default();
        retain_case_renamed_file_checksum(&previous, &mut plan, "Live", "live", "old-sum");
        assert!(plan.file_has_checksum_update("live"));
        let projected = plan.projected_manifest(&previous);
        assert_eq!(
            projected.deferred_files.get("live"),
            Some(&crate::manifest::DeferredFile {
                checksum: "deferred-sum".into(),
                blocks_set: false,
            })
        );
        assert!(!projected.deferred_files.contains_key("Live"));
        assert!(!projected.deferred_files.contains_key("other"));

        let mut reverted = Plan::default();
        reverted.push(PlanItem::noop(Target::File { path: "live".into() }, Decision::LeaveAlone));
        retain_case_renamed_file_checksum(&previous, &mut reverted, "Live", "live", "old-sum");
        reverted.push(PlanItem::orphaned_kept(Target::File { path: "Live".into() }));
        let projected = reverted.projected_manifest(&previous);
        assert_eq!(projected.files.get("live").map(String::as_str), Some("old-sum"));
        assert!(projected.deferred_files.is_empty());

        let mut updated = Plan::default();
        updated.push(PlanItem::write_file("live", "new\n".into(), "new-sum".into()));
        retain_case_renamed_file_checksum(&previous, &mut updated, "Live", "live", "old-sum");
        updated.push(PlanItem::orphaned_kept(Target::File { path: "Live".into() }));
        let projected = updated.projected_manifest(&previous);
        assert_eq!(projected.files.get("live").map(String::as_str), Some("new-sum"));
        assert!(projected.deferred_files.is_empty());

        let initial_len = plan.items().len();
        retain_case_renamed_file_checksum(&previous, &mut plan, "live", "live", "old-sum");
        assert_eq!(plan.items().len(), initial_len);

        previous.set_file("existing", "existing-sum");
        retain_case_renamed_file_checksum(&previous, &mut plan, "old", "existing", "old-sum");
        assert_eq!(plan.items().len(), initial_len);

        retain_case_renamed_file_checksum(&previous, &mut plan, "another-old", "live", "other-sum");
        assert_eq!(plan.items().len(), initial_len);

        let mut empty_previous = Manifest::default();
        let mut empty_plan = Plan::default();
        retain_case_renamed_file_checksum(&empty_previous, &mut empty_plan, "same", "same", "sum");
        assert_eq!(empty_plan.items().len(), 0);
        empty_previous.set_file("live", "existing");
        retain_case_renamed_file_checksum(&empty_previous, &mut empty_plan, "old", "live", "sum");
        assert_eq!(empty_plan.items().len(), 0);
    }

    #[test]
    fn zz_retain_missing_case_renamed_checksum_requires_missing_unupdated_live_path() {
        let mut previous = Manifest::default();
        previous.set_file("Groups", "old-sum");
        previous.deferred_files.insert(
            "Groups".into(),
            crate::manifest::DeferredFile {
                checksum: "stale-sum".into(),
                blocks_set: false,
            },
        );
        let mut held = Plan::default();
        held.push(PlanItem::propose_file("groups", "fresh\n".into(), "fresh-sum".into()));
        held.couple_owned_file_updates(&["groups"], |_| Ok(false)).unwrap();

        retain_missing_case_renamed_file_checksum(&previous, &mut held, "groups", "old-sum");

        let projected = held.projected_manifest(&previous);
        assert_eq!(projected.files.get("groups").map(String::as_str), Some("old-sum"));
        let fresh_checksum = checksum_str("fresh\n");
        assert_eq!(
            projected.deferred_files.get("groups").map(|state| state.checksum.as_str()),
            Some(fresh_checksum.as_str())
        );
        assert!(!projected.deferred_files.contains_key("Groups"));

        let mut already_owned = previous.clone();
        already_owned.set_file("groups", "live-sum");
        let mut no_write = Plan::default();
        retain_missing_case_renamed_file_checksum(&already_owned, &mut no_write, "groups", "old-sum");
        assert!(no_write.items().is_empty());

        let mut normal_write = Plan::default();
        normal_write.push(PlanItem::write_file("groups", "new\n".into(), "new-sum".into()));
        retain_missing_case_renamed_file_checksum(&previous, &mut normal_write, "groups", "old-sum");
        assert_eq!(normal_write.items().len(), 1);
        assert!(normal_write.projected_manifest(&previous).deferred_files.is_empty());
    }

    #[test]
    fn array_preflight_returns_unpaired_json_marker_errors() {
        let text = "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n// >>> anvil-managed: unmatched\n]}}\n";
        let mut hosts = memory_hosts();
        hosts.set("CloudBuild.json", text.to_owned());
        let error = array_host_inputs(
            Path::new("in-memory-markers"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &json_array_catalog(),
            &mut hosts,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Refused JSON array host CloudBuild.json: opening sentinel without its matching close. No plan was produced; no files were changed. Without a matching pair of sentinels the boundary of the generated body cannot be established, so anvil will not write this region rather than risk appending a second copy of it. Restore the missing sentinel around the body anvil generated, or delete the stray one together with the body it was meant to enclose."
        );
    }

    #[test]
    fn toml_array_validation_does_not_resolve_json_placement_metadata() {
        thread_local! {
            static READING_TOML: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let mut hosts = HostTextCache {
            resolve: |_, path| {
                if path == "unrelated.json" && READING_TOML.get() {
                    return Err(app_err!("JSON placement lookup must not run while validating a TOML host"));
                }
                Ok(path.to_owned())
            },
            read: |path| {
                if path.ends_with("config.toml") {
                    READING_TOML.set(true);
                    Ok(Some("[plugins]\ndefault = []\n".to_owned()))
                } else {
                    assert!(path.ends_with("unrelated.json"), "{path:?}");
                    READING_TOML.set(false);
                    Ok(Some("{\"old\": []}\n".to_owned()))
                }
            },
            ..HostTextCache::default()
        };
        let mut manifest = Manifest::default();
        manifest.set_region("unrelated.json", "old", "checksum");
        manifest.json_array_paths.insert(
            RegionKey {
                host: "unrelated.json".to_owned(),
                id: "old".to_owned(),
            },
            vec!["old".to_owned()],
        );
        let (arrays, originals) = array_host_inputs(
            Path::new("in-memory-placement"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &array_catalog(None, true),
            &mut hosts,
        )
        .unwrap();
        assert_eq!(arrays["config.toml"].format, ArrayFormat::Toml);
        assert_eq!(arrays["unrelated.json"].format, ArrayFormat::Json);
        assert_eq!(
            originals,
            HashMap::from([
                ("config.toml".to_owned(), "[plugins]\ndefault = []\n".to_owned()),
                ("unrelated.json".to_owned(), "{\"old\": []}\n".to_owned()),
            ])
        );
    }

    #[test]
    fn active_json_validation_requires_both_a_spec_and_a_body() {
        assert!(is_active_json_write(true, true));
        assert!(!is_active_json_write(true, false));
        assert!(!is_active_json_write(false, true));
        assert!(!is_active_json_write(false, false));
    }

    #[test]
    fn regression_projected_json_placement_returns_resolution_and_read_failures() {
        let mut manifest = Manifest::default();
        manifest.json_array_paths.insert(
            RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut hosts = HostTextCache {
            resolve: |_, _| Err(app_err!("projected resolution refused")),
            read: |_| panic!("resolution failure must stop before reading"),
            ..HostTextCache::default()
        };
        assert_eq!(
            validate_projected_json_placements(Path::new("memory"), &manifest, &Plan::default(), &mut hosts)
                .unwrap_err()
                .to_string(),
            "projected resolution refused"
        );
        hosts.resolve = |_, host| Ok(host.to_owned());
        hosts.read = |_| Err(app_err!("projected read refused"));
        assert_eq!(
            validate_projected_json_placements(Path::new("memory"), &manifest, &Plan::default(), &mut hosts)
                .unwrap_err()
                .to_string(),
            "projected read refused"
        );
    }

    #[test]
    fn regression_json_repair_skips_missing_hosts_but_publishes_all_later_repairs() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("ordinary.json".to_owned()),
                id: RegionId::new("ordinary"),
                body: "/* lexical only */".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .with_json_array_region(crate::JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("z.json".to_owned()),
                    id: RegionId::new("entries"),
                    body: "\"managed\",".to_owned(),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec!["entries".to_owned()],
            })
            .build()
            .unwrap();
        let mut manifest = Manifest::default();
        manifest.json_array_paths.insert(
            RegionKey {
                host: "a.json".to_owned(),
                id: "missing".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut hosts = HostTextCache {
            resolve: |_, host| Ok(host.to_owned()),
            read: |path| {
                assert!(path.ends_with("a.json"), "ordinary hosts must not be repaired: {path:?}");
                Ok(None)
            },
            ..HostTextCache::default()
        };
        let before =
            "{\"entries\":[\n// >>> anvil-managed: entries\n// >>> anvil-managed: entries\n\"managed\",\n// <<< anvil-managed: entries\n]}";
        let after = "{\"entries\":[\n// >>> anvil-managed: entries\n\"managed\",\n// <<< anvil-managed: entries\n]}";
        hosts.set("z.json", before.to_owned());
        let mut plan = Plan::default();
        repair_structural_json_markers(
            Path::new("memory"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &catalog,
            &mut hosts,
            &mut plan,
        )
        .unwrap();
        assert_eq!(hosts.cached("z.json").as_deref(), Some(after));
        assert_eq!(plan.items().len(), 1);
        assert_eq!(plan.items()[0].spliced_host.as_deref(), Some(after));
        assert_eq!(
            plan.items()[0].target,
            Target::Region {
                host: "z.json".to_owned(),
                id: "entries".to_owned(),
            }
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the exhaustive resolver-error matrix; focused resolver and JSON planner tests remain interpreted"
    )]
    fn regression_json_plan_propagates_each_resolution_boundary() {
        thread_local! {
            static RESOLUTION: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((usize::MAX, 0)) };
        }
        fn resolve(_: &Path, host: &str) -> Result<String, AppError> {
            let (fail_at, calls) = RESOLUTION.get();
            RESOLUTION.set((fail_at, calls + 1));
            if fail_at == calls {
                Err(app_err!("JSON resolution refused at {calls}"))
            } else {
                Ok(host.to_owned())
            }
        }
        let catalog = json_array_catalog();
        let mut manifest = Manifest::default();
        manifest.set_region(
            "CloudBuild.json",
            "anvil-source-root",
            checksum_str("\"build\\\\Extensions\\\\Anvil\",\n"),
        );
        manifest.json_array_paths.insert(
            RegionKey {
                host: "CloudBuild.json".to_owned(),
                id: "anvil-source-root".to_owned(),
            },
            vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
        );
        let run = || {
            let mut hosts = HostTextCache {
                resolve,
                read: |_| panic!("all JSON hosts must already be cached"),
                ..HostTextCache::default()
            };
            hosts.set(
                "CloudBuild.json",
                "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n// >>> anvil-managed: anvil-source-root\n\"build\\\\Extensions\\\\Anvil\",\n// <<< anvil-managed: anvil-source-root\n]}}".to_owned(),
            );
            build_plan_with_hosts(
                Path::new("memory"),
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                &manifest,
                &[],
                &catalog,
                &mut hosts,
            )
        };
        RESOLUTION.set((usize::MAX, 0));
        let plan = run().unwrap();
        assert_eq!(plan.refusals().len(), 0);
        let calls = RESOLUTION.get().1;
        assert!(
            calls > 0,
            "the failure-injection loop must exercise at least one resolution boundary"
        );
        for fail_at in 0..calls {
            RESOLUTION.set((fail_at, 0));
            assert_eq!(run().unwrap_err().to_string(), format!("JSON resolution refused at {fail_at}"));
            assert_eq!(RESOLUTION.get().1, fail_at + 1);
        }
    }

    #[test]
    fn regression_catalog_json_dispatch_returns_uncached_read_failures() {
        let catalog = json_array_catalog();
        let mut hosts = HostTextCache {
            resolve: |_, host| Ok(host.to_owned()),
            read: |_| Err(app_err!("JSON dispatch read refused")),
            ..HostTextCache::default()
        };
        let mut plan = Plan::default();
        let error = plan_catalog_artifact(
            Path::new("memory"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &catalog,
            &catalog.artifacts()[0],
            &mut plan,
            &mut hosts,
            &mut ComposedHosts::default(),
            &BTreeSet::new(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "JSON dispatch read refused");
        assert!(plan.items().is_empty());
    }

    #[test]
    fn regression_json_validation_checks_in_sync_requirements_after_ignored_plan_items() {
        let spec = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"required\",".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let before = "{\"entries\":[\n// >>> anvil-managed: entries\n\"required\",\n// <<< anvil-managed: entries\n]}";
        let after = "{\"entries\":[\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n]}";
        let arrays = BTreeMap::from([(
            "config.json".to_owned(),
            ArrayHost {
                format: ArrayFormat::Json,
                paths: vec![spec.path.clone()],
                json_specs: BTreeMap::from([("entries".to_owned(), spec)]),
            },
        )]);
        let mut plan = Plan::default();
        plan.push(PlanItem::write_file("ignored.txt", "ignored".to_owned(), "checksum".to_owned()));
        plan.push(PlanItem::repair_region("ordinary.json", "ignored", "{}".to_owned()));
        plan.push(PlanItem::noop(
            Target::Region {
                host: "config.json".to_owned(),
                id: "ordinary".to_owned(),
            },
            Decision::InSync,
        ));
        plan.push(PlanItem::insync(
            Target::Region {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            "checksum".to_owned(),
        ));
        plan.push(PlanItem::repair_region("config.json", "ordinary", after.to_owned()));
        let mut hosts = memory_hosts();
        hosts.set("config.json", before.to_owned());
        let error = validate_array_plan(
            Path::new("memory"),
            &plan,
            &mut hosts,
            &arrays,
            &mut HashMap::from([("config.json".to_owned(), before.to_owned())]),
        )
        .unwrap_err();
        let expected = "Refused JSON array host config.json: required JSON array entry \"required\" occurs 0 times after composition. No plan was produced; no files were changed. Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.";
        assert_eq!(error.to_string(), expected);
        assert_eq!(hosts.cached("config.json").as_deref(), Some(before));
        let error = validate_array_plan(
            Path::new("memory"),
            &Plan::default(),
            &mut {
                let mut hosts = memory_hosts();
                hosts.set("config.json", after.to_owned());
                hosts
            },
            &arrays,
            &mut HashMap::new(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
    }

    #[test]
    fn regression_json_declared_paths_and_marker_only_writes_keep_validation_order() {
        let spec = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"required\",".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_json_array_region(spec).build().unwrap();
        let before = "{\"entries\":[\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n]}";
        let after = "{\"entries\":[\n// >>> anvil-managed: entries\n\"required\",\n// <<< anvil-managed: entries\n]}";
        let mut hosts = memory_hosts();
        hosts.set("config.json", "{\"entries\":[]}".to_owned());
        let (arrays, _) = array_host_inputs(
            Path::new("memory"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(arrays["config.json"].paths, [vec!["entries".to_owned()]]);
        let mut plan = Plan::default();
        plan.push(PlanItem::repair_region("config.json", "entries", before.to_owned()));
        plan.push(PlanItem::write_region(
            "config.json",
            "entries",
            "\"required\",".to_owned(),
            after.to_owned(),
            "checksum".to_owned(),
        ));
        hosts.set("config.json", after.to_owned());
        validate_array_plan(
            Path::new("memory"),
            &plan,
            &mut hosts,
            &arrays,
            &mut HashMap::from([("config.json".to_owned(), before.to_owned())]),
        )
        .unwrap();
    }

    #[test]
    fn regression_historical_json_inputs_require_a_json_host_even_for_in_memory_metadata() {
        let mut manifest = Manifest::default();
        manifest.set_region("config.txt", "entries", "checksum");
        manifest.json_array_paths.insert(
            RegionKey {
                host: "config.txt".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut paths = BTreeMap::new();
        let mut candidates = BTreeMap::new();
        add_historical_array_inputs(Path::new("memory"), &manifest, &memory_hosts(), &mut paths, &mut candidates).unwrap();
        assert!(paths.is_empty());
        assert!(candidates.is_empty());
    }

    #[test]
    fn regression_tracked_json_repair_requires_intact_visible_markers_and_valid_replacement() {
        let mut spec = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"valid\": true,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", "checksum");
        for text in [
            "{\n\"unterminated\n}",
            "// >>> anvil-managed: settings\n\"unterminated\n",
            "/* outside\n// >>> anvil-managed: settings\nold\n// <<< anvil-managed: settings\n",
        ] {
            assert_eq!(
                repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Json, text),
                None,
                "{text:?}"
            );
        }
        let text = "// >>> anvil-managed: settings\nold\n// <<< anvil-managed: settings\n";
        spec.body = "\"unterminated".to_owned();
        assert_eq!(
            repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Json, text),
            None
        );
        spec.body = "// >>> anvil-managed: settings\n".to_owned();
        assert_eq!(
            repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Json, text),
            None
        );
        spec.body = "/*\n".to_owned();
        let text = "// >>> anvil-managed: settings\nold\n// <<< anvil-managed: settings\n*/\n";
        assert_eq!(
            repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Json, text),
            None
        );
    }

    #[test]
    fn regression_case_renamed_retention_preserves_exact_item_provenance() {
        for (structural, scanner, checksum_update) in [
            (true, true, false),
            (false, true, false),
            (false, false, false),
            (false, true, true),
        ] {
            let mut previous = Manifest::default();
            previous.set_region("config.json", "entries", "old-checksum");
            if structural {
                previous.json_array_paths.insert(
                    RegionKey {
                        host: "config.json".to_owned(),
                        id: "entries".to_owned(),
                    },
                    vec!["items".to_owned()],
                );
            }
            let target = Target::Region {
                host: "Config.json".to_owned(),
                id: "entries".to_owned(),
            };
            let mut plan = Plan::default();
            plan.push(if checksum_update {
                PlanItem::insync(target.clone(), "new-checksum".to_owned())
            } else {
                PlanItem::noop(target.clone(), Decision::LeaveAlone)
            });
            plan_removals_with_array_hosts(
                Path::new("memory"),
                &previous,
                &mut plan,
                &mut case_renamed_json_hosts(),
                &ComposedHosts::default(),
                &if scanner {
                    BTreeSet::from(["Config.json".to_owned()])
                } else {
                    BTreeSet::new()
                },
            )
            .unwrap();
            assert_eq!(plan.items().len(), if checksum_update { 2 } else { 3 });
            if !checksum_update {
                let retained = &plan.items()[1];
                assert_eq!(retained.target, target);
                assert_eq!(retained.rendered_checksum.as_deref(), Some("old-checksum"));
                assert_eq!(retained.json_scanner, structural || scanner);
                assert_eq!(retained.json_array_path, structural.then(|| vec!["items".to_owned()]));
            }
        }
    }

    #[test]
    fn structural_history_keeps_hidden_duplicate_sentinels_out_of_retirement_repair() {
        let text = concat!(
            "{\"entries\": [],\n/*\n",
            "// >>> anvil-managed: retired\n\"protected\",\n// <<< anvil-managed: retired\n",
            "// >>> anvil-managed: retired\n\"protected\",\n// <<< anvil-managed: retired\n",
            "*/\n\"keep\": true}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "retired", checksum_str("\"protected\",\n"));
        manifest.json_array_paths.insert(
            RegionKey {
                host: "config.json".to_owned(),
                id: "retired".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut hosts = memory_hosts();
        hosts.set("config.json", text.to_owned());
        let plan = build_plan_with_hosts(
            Path::new("in-memory-retirement"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty_catalog(),
            &mut hosts,
        )
        .unwrap();
        assert_eq!(plan.refusals().len(), 0);
        assert_eq!(plan.items().len(), 1);
        assert_eq!(plan.items()[0].decision, Decision::OrphanedKept);
        assert_eq!(plan.items()[0].spliced_host, None);
        assert_eq!(hosts.cached("config.json").as_deref(), Some(text));
        assert!(plan.projected_manifest(&manifest).regions.is_empty());
    }

    #[test]
    fn a_later_splice_must_preserve_an_earlier_written_json_regions_required_entry() {
        let spec = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"required\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let before = "{\"entries\": [\n// >>> anvil-managed: entries\n\"required\",\n// <<< anvil-managed: entries\n]}\n";
        let after = "{\"entries\": [\n// >>> anvil-managed: entries\n// <<< anvil-managed: entries\n]}\n";
        let arrays = BTreeMap::from([(
            "config.json".to_owned(),
            ArrayHost {
                format: ArrayFormat::Json,
                paths: vec![spec.path.clone()],
                json_specs: BTreeMap::from([("entries".to_owned(), spec)]),
            },
        )]);
        let mut plan = Plan::default();
        plan.push(PlanItem::write_region(
            "config.json",
            "entries",
            "\"required\",\n".to_owned(),
            before.to_owned(),
            "checksum".to_owned(),
        ));
        plan.push(PlanItem::repair_region("config.json", "ordinary", after.to_owned()));
        let mut hosts = memory_hosts();
        hosts.set("config.json", before.to_owned());
        let error = validate_array_plan(
            Path::new("in-memory-composition"),
            &plan,
            &mut hosts,
            &arrays,
            &mut HashMap::from([("config.json".to_owned(), before.to_owned())]),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Refused JSON array host config.json: required JSON array entry \"required\" occurs 0 times after composition. No plan was produced; no files were changed. Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported."
        );
    }

    #[test]
    fn json_preflight_and_scanner_discovery_return_their_errors() {
        let root = Path::new("scripted-root");
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let mut hosts = HostTextCache {
            resolve: |_, host| Ok(host.to_owned()),
            read: |path| Err(app_err!("scripted host read failure: {}", path.display())),
            ..HostTextCache::default()
        };
        let error = build_plan_with_hosts(root, &workspace, &Manifest::default(), &[], &json_array_catalog(), &mut hosts).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("scripted host read failure: {}", root.join("CloudBuild.json").display())
        );

        let mut manifest = Manifest::default();
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let mut hosts = HostTextCache {
            resolve: |_, _| Err(app_err!("scripted scanner resolution error")),
            ..HostTextCache::default()
        };
        let error = build_plan_with_hosts(root, &workspace, &manifest, &[], &empty_catalog(), &mut hosts).unwrap_err();
        assert_eq!(error.to_string(), "scripted scanner resolution error");

        manifest.set_region("config.json", "retired", "checksum");
        let mut hosts = HostTextCache {
            resolve: |_, host| Ok(host.to_owned()),
            read: |path| Err(app_err!("scripted host read failure: {}", path.display())),
            ..HostTextCache::default()
        };
        let error = build_plan_with_hosts(root, &workspace, &manifest, &[], &empty_catalog(), &mut hosts).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("scripted host read failure: {}", root.join("config.json").display())
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain multi-host refusal aggregation; focused JSON lexical validation and retirement tests remain interpreted"
    )]
    fn every_unsafe_retiring_json_host_is_refused_once_and_other_hosts_still_retire() {
        let mut manifest = Manifest::default();
        manifest.set_file("a.json", checksum_str("{\"previously_owned\":true}\n"));
        for host in ["a.json", "b.json"] {
            manifest.json_scanner_hosts.insert(host.to_owned());
            manifest.set_region(host, "old", checksum_str("old\n"));
        }
        manifest.set_region("z.json", "old", checksum_str("old\n"));
        let mut hosts = memory_hosts();
        hosts.set("a.json", "\"unterminated".to_owned());
        hosts.set("b.json", "/* unterminated".to_owned());
        hosts.set("z.json", "// >>> anvil-managed: old\nold\n// <<< anvil-managed: old\n".to_owned());
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("a.json".to_owned()),
                id: RegionId::new("new"),
                body: "new\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap();
        let plan = build_plan_with_hosts(
            Path::new("in-memory-retirement"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(
            plan.refusals(),
            [
                "Refused to manage a.json [old]: JSON-like host contains an unterminated quoted string; close it before managing regions. This region was left unchanged; other regions in the same file and other artifacts may still be updated. Anvil could not repair this lexical error by restoring a tracked body between intact sentinels. Close the unterminated string or block comment in repository-owned text, repair malformed markers, or correct the generated template, then retry.",
                "Refused to manage b.json [old]: JSON-like host contains an unterminated block comment; close it before managing regions. This region was left unchanged; other regions in the same file and other artifacts may still be updated. Anvil could not repair this lexical error by restoring a tracked body between intact sentinels. Close the unterminated string or block comment in repository-owned text, repair malformed markers, or correct the generated template, then retry.",
                "Refused to manage a.json [new]: JSON-like host contains an unterminated quoted string; close it before managing regions. This region was left unchanged; other regions in the same file and other artifacts may still be updated. Anvil could not repair this lexical error by restoring a tracked body between intact sentinels. Close the unterminated string or block comment in repository-owned text, repair malformed markers, or correct the generated template, then retry.",
            ]
        );
        assert_eq!(
            plan.items()
                .iter()
                .map(|item| match &item.target {
                    Target::Region { host, id } => (host.as_str(), id.as_str(), item.decision, item.spliced_host.as_deref()),
                    Target::File { .. } => panic!("retiring regions must not plan owned-file changes"),
                })
                .collect::<Vec<_>>(),
            [
                ("a.json", "old", Decision::LeaveAlone, None),
                ("b.json", "old", Decision::LeaveAlone, None),
                ("a.json", "new", Decision::LeaveAlone, None),
                ("z.json", "old", Decision::Remove, Some("")),
            ]
        );
    }

    #[test]
    fn array_placement_validation_is_scoped_to_the_recorded_json_host_and_format() {
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let root = Path::new("in-memory-placement");
        let catalog = array_catalog(None, true);
        let mut manifest = Manifest::default();
        manifest.json_array_paths.insert(
            RegionKey {
                host: "unrelated.json".to_owned(),
                id: "retired".to_owned(),
            },
            vec!["old".to_owned()],
        );
        let text = concat!(
            "# \"\n[plugins]\ndefault = []\nvalue = \"\"\"\n",
            "// >>> anvil-managed: retired\nbody\n// <<< anvil-managed: retired\n\"\"\"\n",
        );
        text.parse::<toml_edit::DocumentMut>().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("config.toml", text.to_owned());
        let (_, originals) = array_host_inputs(root, &workspace, &manifest, &catalog, &mut hosts).unwrap();
        assert_eq!(originals, HashMap::from([("config.toml".to_owned(), text.to_owned())]));

        let text = "{ \"EnlistmentRootPaths\": { \"SourceRootDirs\": [\n// >>> anvil-managed: retired\n\"old\",\n// <<< anvil-managed: retired\n]}}\n";
        let mut manifest = Manifest::default();
        manifest.json_array_paths.insert(
            RegionKey {
                host: "unrelated.json".to_owned(),
                id: "retired".to_owned(),
            },
            vec!["different".to_owned()],
        );
        let mut hosts = memory_hosts();
        hosts.set("CloudBuild.json", text.to_owned());
        let (_, originals) = array_host_inputs(root, &workspace, &manifest, &json_array_catalog(), &mut hosts).unwrap();
        assert_eq!(originals, HashMap::from([("CloudBuild.json".to_owned(), text.to_owned())]));
    }

    #[test]
    fn survivor_xml_placement_errors_and_toml_special_cases_are_syntax_specific() {
        let expected = "the XML document element is self-closing, so it cannot contain a managed region";
        for text in [
            "<root />\n",
            "<!-- >>> anvil-managed: survivor -->\n<!-- <<< anvil-managed: survivor -->\n<root />\n",
        ] {
            assert_eq!(region_placement("survivor", CommentSyntax::Xml, Some(text)).unwrap_err(), expected);
        }
        let error = region_placement("survivor", CommentSyntax::Xml, Some("<root>\n</other>\n")).unwrap_err();
        assert_eq!(error, "the XML host closes `other` while `root` is still open");
    }

    #[test]
    fn survivor_marker_text_hidden_in_host_values_does_not_refuse_an_absent_region() {
        for (host, text) in [
            (
                "config.toml",
                "value = '''\n<!-- >>> anvil-managed: survivor -->\nbody\n<!-- <<< anvil-managed: survivor -->\n'''\n",
            ),
            (
                "host.txt",
                "<root>\n<![CDATA[\n<!-- >>> anvil-managed: survivor -->\nbody\n<!-- <<< anvil-managed: survivor -->\n]]>\n</root>\n",
            ),
        ] {
            let mut plan = Plan::default();
            let spec = RegionSpec {
                host: HostSelector::Path(host.to_owned()),
                id: RegionId::new("survivor"),
                body: "managed\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            };
            assert!(!refuse_region_syntax_change(
                &mut plan,
                &Manifest::default(),
                host,
                &spec,
                Some(text),
                HostScanner::for_path(host)
            ));
            assert_eq!(plan.refusals().len(), 0);
            assert!(plan.items().is_empty());
        }
    }
    #[test]
    fn update_returns_a_late_manifest_read_error_before_publishing_any_changes() {
        let root = Path::new("workspace");
        let catalog = empty_catalog();
        let error = run_update_with(
            &catalog,
            &local_only(),
            root,
            |start| {
                assert_eq!(start, root);
                Ok((root.to_owned(), Manifest::default(), false))
            },
            |path, _| {
                assert_eq!(path, root);
                Ok((Plan::default(), Vec::new()))
            },
            |path| {
                assert_eq!(path, Manifest::path_for(root));
                Err(ohno::app_err!("injected late manifest read failure"))
            },
            |_, _, _| panic!("a failed manifest read must prevent all publication"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected late manifest read failure"), "{error}");
    }

    #[test]
    fn update_returns_the_manifest_snapshot_from_before_planning() {
        let root = Path::new("workspace");
        let catalog = empty_catalog();
        let mut initial = Manifest::default();
        initial.files.insert("file".into(), "old-sum".into());
        initial.deferred_files.insert(
            "file".into(),
            crate::manifest::DeferredFile {
                checksum: "new-sum".into(),
                blocks_set: true,
            },
        );
        let mut promoted = initial.clone();
        promoted.files.insert("file".into(), "new-sum".into());
        promoted.deferred_files.clear();
        let current_manifest = promoted.to_toml();

        let outcome = run_update_with(
            &catalog,
            &Cli {
                dry_run: true,
                no_backends: true,
                ..Cli::default()
            },
            root,
            |_| Ok((root.to_owned(), initial.clone(), false)),
            |_, manifest| {
                *manifest = promoted.clone();
                Ok((Plan::default(), Vec::new()))
            },
            |_| Ok(Some(current_manifest)),
            |_, _, _| panic!("dry run must not publish"),
        )
        .unwrap();

        assert_eq!(outcome.previous_manifest, initial);
    }

    #[test]
    fn expanded_owned_section_conflicts_with_a_member_region() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file_section("crates/example/Cargo.toml", "section", "body"))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::EachMemberManifest,
                id: RegionId::new("managed"),
                body: "body".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();
        let workspace = Workspace {
            members: vec![crate::workspace::WorkspaceMember {
                manifest_relpath: "crates/example/Cargo.toml".to_owned(),
            }],
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: true,
        };

        let error = validate_expanded_section_ownership(&workspace, &[], &catalog).unwrap_err();
        assert!(error.to_string().contains("conflict with managed-region host"), "{error}");
    }

    #[test]
    fn build_plan_propagates_expanded_section_ownership_conflicts() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file_section("crates/example/Cargo.toml", "section", "body"))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::EachMemberManifest,
                id: RegionId::new("managed"),
                body: "body".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();
        let workspace = Workspace {
            members: vec![crate::workspace::WorkspaceMember {
                manifest_relpath: "crates/example/Cargo.toml".to_owned(),
            }],
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: true,
        };

        let error = build_plan(Path::new("workspace"), &workspace, &Manifest::default(), &[], &catalog).unwrap_err();
        assert!(error.to_string().contains("conflict with managed-region host"), "{error}");
    }

    #[test]
    fn inactive_backend_sections_do_not_conflict_with_regions() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::backend_file_section(
                Backend::GitHub,
                "crates/example/Cargo.toml",
                "github-only",
                "body",
            ))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::EachMemberManifest,
                id: RegionId::new("managed"),
                body: "body".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();
        let workspace = Workspace {
            members: vec![crate::workspace::WorkspaceMember {
                manifest_relpath: "crates/example/Cargo.toml".to_owned(),
            }],
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: true,
        };

        validate_expanded_section_ownership(&workspace, &[], &catalog).unwrap();
    }

    #[test]
    fn owned_section_planning_propagates_resolution_and_read_failures() {
        fn fail_resolution(_: &Path, _: &str) -> Result<String, AppError> {
            Err(ohno::app_err!("injected section resolution failure"))
        }

        fn fail_read(_: &Path) -> Result<Option<String>, AppError> {
            Err(ohno::app_err!("injected section read failure"))
        }

        #[expect(
            clippy::unnecessary_wraps,
            reason = "the injected resolver must match HostTextCache's fallible function-pointer seam"
        )]
        fn preserve_path(_: &Path, path: &str) -> Result<String, AppError> {
            Ok(path.to_owned())
        }

        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file_section("owned.just", "section", "body"))
            .build()
            .unwrap();
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: true,
        };

        let mut resolution_hosts = HostTextCache {
            resolve: fail_resolution,
            ..HostTextCache::default()
        };
        let error = build_plan_with_hosts(
            Path::new("workspace"),
            &workspace,
            &Manifest::default(),
            &[],
            &catalog,
            &mut resolution_hosts,
        )
        .unwrap_err();
        assert_eq!(error.message(), "injected section resolution failure");

        let mut read_hosts = HostTextCache {
            resolve: preserve_path,
            read: fail_read,
            ..HostTextCache::default()
        };
        let error = build_plan_with_hosts(
            Path::new("workspace"),
            &workspace,
            &Manifest::default(),
            &[],
            &catalog,
            &mut read_hosts,
        )
        .unwrap_err();
        assert_eq!(error.message(), "injected section read failure");
    }

    #[test]
    fn owned_sections_compose_active_nonempty_bodies_only() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file_section(".anvil/composed", "empty", "\n"))
            .with_artifact(Artifact::backend_file_section(
                Backend::GitHub,
                ".anvil/github-only",
                "github",
                "github-only",
            ))
            .with_artifact(Artifact::owned_file_section(".anvil/composed", "body", "\r\nbody\r\n"))
            .build()
            .unwrap();

        let files = compose_owned_file_sections(&catalog, &[]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, ".anvil/composed");
        assert_eq!(files[0].body, "body\n");
    }

    #[test]
    fn justfile_scaffold_is_seeded_only_for_the_absent_import_region() {
        let spec = RegionSpec {
            host: HostSelector::Path(artifacts::justfile::JUSTFILE_PATH.to_owned()),
            id: RegionId::new(artifacts::justfile::JUSTFILE_REGION_ID),
            body: "body".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        for (host, id, current, expected_seed) in [
            (
                artifacts::justfile::JUSTFILE_PATH,
                artifacts::justfile::JUSTFILE_REGION_ID,
                None,
                true,
            ),
            (
                artifacts::justfile::JUSTFILE_PATH,
                artifacts::justfile::JUSTFILE_REGION_ID,
                Some("existing".to_owned()),
                false,
            ),
            ("Other", artifacts::justfile::JUSTFILE_REGION_ID, None, false),
            (artifacts::justfile::JUSTFILE_PATH, "other", None, false),
        ] {
            let mut hosts = HostTextCache::default();
            let mut candidate = spec.clone();
            candidate.id = RegionId::new(id);
            let result = seed_justfile_scaffold_if_absent(&mut hosts, host, &candidate, current.clone());
            if expected_seed {
                let scaffold = artifacts::justfile::scaffold();
                assert_eq!(result.as_deref(), Some(scaffold));
                assert_eq!(hosts.cached(host).as_deref(), Some(scaffold));
            } else {
                assert_eq!(result, current);
                assert!(!hosts.texts.contains_key(host));
            }
        }
    }

    /// Minimal identity for tests that exercise catalog mechanics rather than
    /// the built-in catalog's full embedded artifact set.
    fn test_cli() -> CliMeta {
        CliMeta::new("anvil")
    }

    fn array_catalog(ordinary: Option<RegionSpec>, array_first: bool) -> Catalog {
        let array = TomlArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("entries"),
                body: "\"required\",\n".to_owned(),
                syntax: CommentSyntax::Hash,
            },
            path: vec!["plugins".to_owned(), "default".to_owned()],
        };
        let mut builder = Catalog::builder(test_cli());
        if array_first {
            builder = builder.with_toml_array_region(array.clone());
        }
        if let Some(ordinary) = ordinary {
            builder = builder.with_artifact(Artifact::region(ordinary));
        }
        if !array_first {
            builder = builder.with_toml_array_region(array);
        }
        builder.build().unwrap()
    }

    fn array_plan(text: &str, manifest: &Manifest, catalog: &Catalog) -> Result<Plan, AppError> {
        let mut hosts = memory_hosts();
        hosts.set("config.toml", text.to_owned());
        hosts.newlines.insert("config.toml".to_owned(), crate::region::text_newline(text));
        build_plan_with_hosts(
            Path::new("in-memory-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            manifest,
            &[],
            catalog,
            &mut hosts,
        )
    }

    fn json_array_catalog() -> Catalog {
        Catalog::builder(test_cli())
            .with_json_array_region(crate::JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("CloudBuild.json".to_owned()),
                    id: RegionId::new("anvil-source-root"),
                    body: "\"build\\\\Extensions\\\\Anvil\",\n".to_owned(),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
            })
            .build()
            .unwrap()
    }

    fn json_array_plan(text: &str, manifest: &Manifest, catalog: &Catalog) -> Result<Plan, AppError> {
        let mut hosts = memory_hosts();
        hosts.set("CloudBuild.json", text.to_owned());
        hosts
            .newlines
            .insert("CloudBuild.json".to_owned(), crate::region::text_newline(text));
        build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            manifest,
            &[],
            catalog,
            &mut hosts,
        )
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain missing-host orchestration; focused scaffolding, cache and JSON planner tests remain interpreted"
    )]
    fn json_array_missing_host_skips_preflight_repair_and_scaffolds() {
        let catalog = Catalog::builder(test_cli())
            .with_json_array_region(crate::JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("config.json".to_owned()),
                    id: RegionId::new("entries"),
                    body: "\"managed\",\n".to_owned(),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec!["entries".to_owned()],
            })
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.texts.insert("config.json".to_owned(), None);

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(plan.items().len(), 1);
        assert!(hosts.cached("config.json").unwrap().contains("\"managed\","));
    }

    #[test]
    fn non_json_scanner_provenance_is_ignored() {
        let mut manifest = Manifest::default();
        manifest.json_scanner_hosts.insert("settings.txt".to_owned());

        let scanner_hosts = recorded_json_scanner_hosts(Path::new("in-memory-json-array-tests"), &manifest, &memory_hosts()).unwrap();

        assert!(scanner_hosts.is_empty());
    }

    fn memory_hosts() -> HostTextCache<'static> {
        HostTextCache {
            resolve: |root, path| crate::io::resolve_case_insensitive_with(root, path, |_, _| Ok(None)),
            ..HostTextCache::default()
        }
    }

    fn dependabot_plan(configurations: [Option<&str>; 2], backends: &[Backend]) -> (Plan, HostTextCache<'static>) {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(artifacts::github::setup_action())
            .with_artifact(artifacts::github::pr_impl_workflow())
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        for (path, text) in [".github/dependabot.yml", ".github/dependabot.yaml"]
            .into_iter()
            .zip(configurations)
        {
            hosts.texts.insert(path.to_owned(), text.map(str::to_owned));
        }
        let mut plan = Plan::default();
        plan_dependabot_exclusions(Path::new("memory"), backends, &catalog, &mut plan, &mut hosts).unwrap();
        (plan, hosts)
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain both configuration spellings; focused Dependabot patching and in-memory planning remain interpreted"
    )]
    fn github_generation_patches_either_dependabot_spelling_without_tracking_it() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n  schedule: {interval: weekly}\n";
        for (configurations, path) in [
            ([Some(source), None], ".github/dependabot.yml"),
            ([None, Some(source)], ".github/dependabot.yaml"),
        ] {
            let (plan, hosts) = dependabot_plan(configurations, &[Backend::GitHub]);
            assert_eq!(plan.items().len(), 1);
            assert_eq!(plan.items()[0].target, Target::File { path: path.to_owned() });
            let updated = hosts.cached(path).unwrap();
            assert!(updated.contains(".anvil/github/actions/setup/action.yml"));
            assert!(updated.contains(".github/workflows/anvil-pr-impl.yml"));
            assert_eq!(plan.projected_manifest(&Manifest::default()), Manifest::default());
            let rerun = if path == ".github/dependabot.yml" {
                [Some(updated.as_str()), None]
            } else {
                [None, Some(updated.as_str())]
            };
            assert_eq!(dependabot_plan(rerun, &[Backend::GitHub]).0.dry_run_exit_code(), 0);
        }
    }

    #[test]
    fn dependabot_patches_do_not_recreate_retired_configuration() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        for (recorded, resolved) in [
            (".github/dependabot.yml", ".github/dependabot.yml"),
            (".github/Dependabot.yml", ".github/dependabot.yml"),
            (".github/dependabot.yaml", ".github/dependabot.yaml"),
        ] {
            let catalog = Catalog::builder(test_cli())
                .with_artifact(artifacts::github::setup_action())
                .build()
                .unwrap();
            let mut hosts = memory_hosts();
            hosts.resolve = |_, path| Ok(path.to_ascii_lowercase());
            hosts.texts.insert(".github/dependabot.yml".to_owned(), None);
            hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
            hosts.set(resolved, source.to_owned());
            let mut plan = Plan::default();
            plan.push(PlanItem::remove_file(recorded));
            plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
            assert_eq!(plan.items().len(), 1);
            assert_eq!(plan.items()[0].decision, Decision::Remove);
            assert_eq!(plan.refusals().len(), 0);
        }
    }

    #[test]
    fn dependabot_exclusions_follow_the_owned_files_resolved_casing() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        let catalog = Catalog::builder(test_cli())
            .with_artifact(artifacts::github::pr_impl_workflow())
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.resolve = |_, path| {
            Ok(if path == ".github/workflows/anvil-pr-impl.yml" {
                ".github/workflows/Anvil-PR-Impl.yml".to_owned()
            } else {
                path.to_owned()
            })
        };
        hosts.set(".github/dependabot.yml", source.to_owned());
        hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
        let mut plan = Plan::default();
        plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
        let updated = hosts.cached(".github/dependabot.yml").unwrap();
        assert!(updated.contains(".github/workflows/Anvil-PR-Impl.yml"));
        assert!(!updated.contains(".github/workflows/anvil-pr-impl.yml"));
    }

    #[test]
    fn survivor_dependabot_resolution_failures_stop_full_planning_in_spelling_order() {
        let root = Path::new("in-memory-dependabot-planning");
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file(".github/workflows/generated.yml", "generated"))
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.resolve = |_, path| {
            if path.starts_with(".github/dependabot.") {
                bail!("cannot resolve {path}");
            }
            Ok(path.to_owned())
        };
        hosts.read = |path| {
            assert_eq!(path.file_name().unwrap(), "generated.yml");
            Ok(None)
        };
        let error = build_plan_with_hosts(root, &workspace, &Manifest::default(), &[Backend::GitHub], &catalog, &mut hosts).unwrap_err();
        assert_eq!(error.message(), "cannot resolve .github/dependabot.yml");
        assert!(!hosts.texts.contains_key(".github/dependabot.yml"));
        assert!(!hosts.texts.contains_key(".github/dependabot.yaml"));
    }

    #[test]
    fn survivor_dependabot_read_failures_leave_the_plan_and_configuration_cache_unchanged() {
        let root = Path::new("memory");
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file(".github/workflows/generated.yml", "generated"))
            .build()
            .unwrap();
        for path in [".github/dependabot.yml", ".github/dependabot.yaml"] {
            let mut hosts = memory_hosts();
            hosts.texts.insert(".github/dependabot.yml".to_owned(), None);
            hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
            hosts.texts.remove(path);
            hosts.read = |path| Err(ohno::app_err!("cannot read {}", path.display()));
            let mut plan = Plan::default();
            let error = plan_dependabot_exclusions(root, &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap_err();
            assert_eq!(error.message(), format!("cannot read {}", root.join(path).display()));
            assert!(plan.items().is_empty());
            assert_eq!(plan.refusals().len(), 0);
            assert!(!hosts.texts.contains_key(path));
        }
    }

    #[test]
    fn dependabot_path_resolution_errors_do_not_plan_partial_patches() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(artifacts::github::pr_impl_workflow())
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.resolve = |_, path| {
            if path.starts_with(".github/workflows/") {
                bail!("ambiguous owned-file casing");
            }
            Ok(path.to_owned())
        };
        hosts.set(".github/dependabot.yml", "version: 2\nupdates: []\n".to_owned());
        hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
        let mut plan = Plan::default();
        let error = plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap_err();
        assert!(error.to_string().contains("ambiguous owned-file casing"));
        assert!(plan.items().is_empty());
    }

    #[test]
    fn dependabot_retirement_path_resolution_errors_are_reported() {
        for item in [
            PlanItem::remove_file(".github/Dependabot.yml"),
            PlanItem::noop(
                Target::Region {
                    host: ".github/Dependabot.yml".to_owned(),
                    id: "retired-policy".to_owned(),
                },
                Decision::LeaveAlone,
            ),
        ] {
            let catalog = Catalog::builder(test_cli())
                .with_artifact(artifacts::github::setup_action())
                .build()
                .unwrap();
            let mut hosts = memory_hosts();
            hosts.resolve = |_, path| {
                assert_eq!(path, ".github/Dependabot.yml");
                bail!("cannot resolve retired configuration");
            };
            let mut plan = Plan::default();
            plan.push(item);
            let error = plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap_err();
            assert!(error.to_string().contains("cannot resolve retired configuration"));
            assert_eq!(plan.items().len(), 1);
        }
    }

    #[test]
    fn dependabot_region_retirement_does_not_skip_the_repository_file_patch() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        let catalog = Catalog::builder(test_cli())
            .with_artifact(artifacts::github::setup_action())
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.set(".github/dependabot.yml", source.to_owned());
        hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
        let mut plan = Plan::default();
        plan.push(PlanItem::remove_region(".github/dependabot.yml", "old-policy", source.to_owned()));
        plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
        assert_eq!(plan.items().len(), 2);
        assert!(matches!(plan.items()[1].target, Target::File { .. }));
        assert_eq!(plan.items()[1].decision, Decision::Write);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain refused configuration retirement policy; focused patching, refusal and retirement tests remain interpreted"
    )]
    fn dependabot_patches_preserve_refused_retired_region_bodies() {
        let original = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        let edited = format!("{original}  schedule: {{interval: monthly}}\n");
        let source = upsert_region("", "retired-policy", &edited, CommentSyntax::Hash).unwrap();
        for host in [".github/Dependabot.yml", ".github/Dependabot.yaml"] {
            let catalog = Catalog::builder(test_cli())
                .with_artifact(artifacts::github::setup_action())
                .build()
                .unwrap();
            let mut manifest = Manifest::default();
            manifest.set_region(host, "retired-policy", checksum_str(original));
            let mut hosts = memory_hosts();
            hosts.resolve = |_, path| Ok(path.to_ascii_lowercase());
            hosts.texts.insert(".github/dependabot.yml".to_owned(), None);
            hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
            let resolved = host.to_ascii_lowercase();
            hosts.set(&resolved, source.clone());
            let mut plan = Plan::default();
            plan_removals_with_array_hosts(
                Path::new("memory"),
                &manifest,
                &mut plan,
                &mut hosts,
                &ComposedHosts::default(),
                &BTreeSet::new(),
            )
            .unwrap();
            assert_eq!(plan.refusals().len(), 1);
            plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
            assert_eq!(plan.items().len(), 1);
            assert_eq!(plan.items()[0].decision, Decision::LeaveAlone);
            assert_eq!(hosts.cached(&resolved).as_deref(), Some(source.as_str()));
            assert_eq!(plan.projected_manifest(&manifest).regions, manifest.regions);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain duplicate configuration retirement policy; focused configuration refusal and retirement tests remain interpreted"
    )]
    fn dependabot_duplicate_spellings_include_refused_retired_configs() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        let edited = format!("{source}  schedule: {{interval: monthly}}\n");
        let protected_source = upsert_region("", "retired-policy", &edited, CommentSyntax::Hash).unwrap();
        for (protected, other) in [
            (".github/Dependabot.yml", ".github/dependabot.yaml"),
            (".github/Dependabot.yaml", ".github/dependabot.yml"),
        ] {
            let catalog = Catalog::builder(test_cli())
                .with_artifact(artifacts::github::setup_action())
                .build()
                .unwrap();
            let mut manifest = Manifest::default();
            manifest.set_region(protected, "retired-policy", checksum_str(source));
            let mut hosts = memory_hosts();
            hosts.resolve = |_, path| Ok(path.to_ascii_lowercase());
            let resolved = protected.to_ascii_lowercase();
            hosts.set(&resolved, protected_source.clone());
            hosts.set(other, source.to_owned());
            let mut plan = Plan::default();
            plan_removals_with_array_hosts(
                Path::new("memory"),
                &manifest,
                &mut plan,
                &mut hosts,
                &ComposedHosts::default(),
                &BTreeSet::new(),
            )
            .unwrap();
            assert_eq!(plan.refusals().len(), 1);
            plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
            assert_eq!(plan.items().len(), 1);
            assert_eq!(plan.items()[0].decision, Decision::LeaveAlone);
            assert_eq!(plan.refusals().len(), 2);
            assert_eq!(
                plan.refusals()[1],
                "Refused to add Dependabot exclusions: both .github/dependabot.yml and .github/dependabot.yaml exist. \
                 Keep one configuration file and rerun cargo anvil; both files were left unchanged."
            );
            assert_eq!(hosts.cached(&resolved).as_deref(), Some(protected_source.as_str()));
            assert_eq!(hosts.cached(other).as_deref(), Some(source));
            assert_eq!(plan.projected_manifest(&manifest).regions, manifest.regions);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain configuration retirement policy; focused Dependabot patching and retirement tests remain interpreted"
    )]
    fn dependabot_file_removal_disambiguates_the_remaining_configuration() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        for (retired, remaining) in [
            (".github/Dependabot.yml", ".github/dependabot.yaml"),
            (".github/Dependabot.yaml", ".github/dependabot.yml"),
        ] {
            let catalog = Catalog::builder(test_cli())
                .with_artifact(artifacts::github::setup_action())
                .build()
                .unwrap();
            let mut hosts = memory_hosts();
            hosts.resolve = |_, path| Ok(path.to_ascii_lowercase());
            hosts.set(".github/dependabot.yml", source.to_owned());
            hosts.set(".github/dependabot.yaml", source.to_owned());
            let mut plan = Plan::default();
            plan.push(PlanItem::remove_file(retired));
            plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
            let expected = crate::dependabot::update(source, &[".anvil/github/actions/setup/action.yml"])
                .unwrap()
                .unwrap();
            assert_eq!(plan.items().len(), 2);
            assert_eq!(plan.items()[0].decision, Decision::Remove);
            assert_eq!(
                plan.items()[1].target,
                Target::File {
                    path: remaining.to_owned()
                }
            );
            assert_eq!(plan.items()[1].decision, Decision::Write);
            assert_eq!(plan.items()[1].rendered.as_deref(), Some(expected.as_str()));
            assert_eq!(plan.refusals().len(), 0);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain customized configuration retirement policy; focused patching, refusal and retirement tests remain interpreted"
    )]
    fn dependabot_customized_file_retirement_still_allows_the_unowned_patch() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        let catalog = Catalog::builder(test_cli())
            .with_artifact(artifacts::github::setup_action())
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.set(".github/dependabot.yml", source.to_owned());
        hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
        let mut plan = Plan::default();
        plan.push(PlanItem::orphaned_kept(Target::File {
            path: ".github/dependabot.yml".to_owned(),
        }));
        plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
        let expected = crate::dependabot::update(source, &[".anvil/github/actions/setup/action.yml"])
            .unwrap()
            .unwrap();
        assert_eq!(plan.items().len(), 2);
        assert_eq!(plan.items()[0].decision, Decision::OrphanedKept);
        assert_eq!(plan.items()[1].decision, Decision::Write);
        assert_eq!(plan.items()[1].rendered.as_deref(), Some(expected.as_str()));
        assert_eq!(hosts.cached(".github/dependabot.yml").as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn generation_leaves_absent_inapplicable_and_opted_out_dependabot_jobs_alone() {
        let opted_out = concat!(
            "# anvil: keep-generated-action-updates\n",
            "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n",
        );
        for (configurations, backends) in [
            ([None, None], vec![Backend::GitHub]),
            ([Some("version: 2\nupdates: []\n"), None], vec![Backend::GitHub]),
            ([Some("not even YAML: ["), None], vec![Backend::Ado]),
            ([Some(opted_out), None], vec![Backend::GitHub]),
        ] {
            let (plan, _) = dependabot_plan(configurations, &backends);
            assert_eq!(plan.dry_run_exit_code(), 0);
            assert!(plan.items().is_empty());
        }
    }

    #[test]
    fn unsafe_dependabot_configuration_fails_drift_checks_without_writing() {
        for configurations in [
            [Some("version: 2\nupdates: ["), None],
            [Some("version: 2\nupdates: []\n"), Some("version: 2\nupdates: []\n")],
        ] {
            let (plan, hosts) = dependabot_plan(configurations, &[Backend::GitHub]);
            assert_eq!(plan.dry_run_exit_code(), 1);
            assert!(plan.items().is_empty());
            assert!(plan.refusals()[0].contains("left unchanged"));
            assert_eq!(hosts.cached(".github/dependabot.yml").as_deref(), configurations[0]);
            assert_eq!(hosts.cached(".github/dependabot.yaml").as_deref(), configurations[1]);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain configuration ownership policy; focused Dependabot patching and ownership tests remain interpreted"
    )]
    fn dependabot_patches_do_not_overwrite_catalog_owned_configuration() {
        let source = "version: 2\nupdates:\n- package-ecosystem: github-actions\n  directory: /\n";
        for owner in [
            Artifact::owned_file(".github/dependabot.yml", source),
            Artifact::owned_file_section(".github/dependabot.yml", "repository-policy", source),
            Artifact::region(RegionSpec {
                host: HostSelector::Path(".github/dependabot.yml".to_owned()),
                id: RegionId::new("repository-policy"),
                body: String::new(),
                syntax: CommentSyntax::Hash,
            }),
        ] {
            let catalog = Catalog::builder(test_cli())
                .with_artifact(artifacts::github::setup_action())
                .with_artifact(owner)
                .build()
                .unwrap();
            let mut hosts = memory_hosts();
            hosts.set(".github/dependabot.yml", source.to_owned());
            hosts.texts.insert(".github/dependabot.yaml".to_owned(), None);
            let mut plan = Plan::default();
            plan_dependabot_exclusions(Path::new("memory"), &[Backend::GitHub], &catalog, &mut plan, &mut hosts).unwrap();
            assert_eq!(plan.dry_run_exit_code(), 1);
            assert!(plan.items().is_empty());
            assert!(plan.refusals()[0].contains("Add generated-file exclusions to its catalog source instead"));
            assert_eq!(hosts.cached(".github/dependabot.yml").as_deref(), Some(source));
        }
    }

    fn case_renamed_json_hosts() -> HostTextCache<'static> {
        HostTextCache {
            resolve: |root, path| {
                crate::io::resolve_case_insensitive_with(root, path, |_, name| {
                    Ok(name.eq_ignore_ascii_case("config.json").then(|| "Config.json".to_owned()))
                })
            },
            ..HostTextCache::default()
        }
    }

    #[test]
    fn survivor_planning_read_errors_return_without_publication_or_fixture_writes() {
        let root = Path::new("in-memory-planning-read-failure");
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let hosts = || HostTextCache {
            resolve: |_, _| Ok(".".to_owned()),
            read: |path| {
                assert_eq!(path, Path::new("in-memory-planning-read-failure").join("."));
                Err(ohno::app_err!("scripted host read refusal"))
            },
            ..HostTextCache::default()
        };
        let error = repair_or_refuse(root, &mut Plan::default(), &mut hosts(), ".", "region", CommentSyntax::Hash, false)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "scripted host read refusal");
        let mut previous = Manifest::default();
        previous.set_file("bad.txt", "old-checksum");
        let error = build_plan_with_hosts(root, &workspace, &previous, &[], &empty_catalog(), &mut hosts())
            .unwrap_err()
            .to_string();
        assert_eq!(error, "scripted host read refusal");
        let array = TomlArrayRegionSpec {
            region: campaign_region("bad.toml", "entries", "\"managed\","),
            path: vec!["items".to_owned()],
        };
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_toml_array_region(array)
            .build()
            .unwrap();
        let error = array_host_inputs(root, &workspace, &Manifest::default(), &catalog, &mut hosts())
            .unwrap_err()
            .to_string();
        assert_eq!(error, "scripted host read refusal");
    }

    #[test]
    fn survivor_array_host_errors_require_either_current_ownership_or_any_retired_owner() {
        let root = Path::new("in-memory-array-ownership");
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let array = TomlArrayRegionSpec {
            region: campaign_region("bad.toml", "entries", "\"managed\","),
            path: vec!["items".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_toml_array_region(array).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("bad.toml", "items = [".to_owned());
        let error = array_host_inputs(root, &workspace, &Manifest::default(), &catalog, &mut hosts).unwrap_err();
        assert!(error.to_string().contains("bad.toml"), "{error}");

        let mut manifest = Manifest::default();
        manifest.set_region("bad.toml", "retired", "checksum");
        manifest.set_region("other.txt", "unrelated", "checksum");
        let error = array_host_inputs(root, &workspace, &manifest, &empty_catalog(), &mut hosts).unwrap_err();
        assert!(error.to_string().contains("bad.toml"), "{error}");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the complete retirement policy scenario; focused retirement and lexical tests remain interpreted"
    )]
    fn survivor_retirement_continues_after_ambiguity_and_ignores_xml_cdata_evidence() {
        let text = "<!--\n# >>> anvil-managed: retired\nhash\n# <<< anvil-managed: retired\n-->\n<root>\n\
                    <![CDATA[\n<!-- >>> anvil-managed: retired -->\nxml\n<!-- <<< anvil-managed: retired -->\n]]>\n</root>\n";
        assert_eq!(
            infer_recorded_region_syntax(Some(text), HostScanner::Lines, "host.txt", "retired", "unmatched").unwrap(),
            CommentSyntax::Hash
        );
        let ambiguous = "# >>> anvil-managed: retired\nsame\n# <<< anvil-managed: retired\n\
                         // >>> anvil-managed: retired\nsame\n// <<< anvil-managed: retired\n";
        let removable = "# >>> anvil-managed: retired\nowned\n# <<< anvil-managed: retired\n";
        let mut previous = Manifest::default();
        previous.set_region("a.txt", "retired", checksum_str("same\n"));
        previous.set_region("z.txt", "retired", checksum_str("owned\n"));
        let mut hosts = memory_hosts();
        hosts.set("a.txt", ambiguous.to_owned());
        hosts.set("z.txt", removable.to_owned());
        let mut plan = Plan::default();
        plan_removals(
            Path::new("in-memory-retirement"),
            &previous,
            &mut plan,
            &mut hosts,
            &ComposedHosts::default(),
        )
        .unwrap();
        assert_eq!(plan.refusals().len(), 1);
        assert!(plan.items().iter().any(|item| item.decision == Decision::Remove
            && item.target
                == Target::Region {
                    host: "z.txt".to_owned(),
                    id: "retired".to_owned()
                }));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain every resolver failure; focused cache-error tests and successful planning remain interpreted"
    )]
    fn survivor_every_host_resolution_failure_is_returned_before_publication() {
        assert_host_resolution_failures(Path::new("in-memory-owned-file-resolution"), true);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain every resolver failure; focused cache-error tests and successful planning remain interpreted"
    )]
    fn survivor_region_host_resolution_failures_are_returned_before_publication() {
        assert_host_resolution_failures(Path::new("in-memory-survivor-resolution"), false);
    }

    fn assert_host_resolution_failures(repo_root: &Path, include_owned_file: bool) {
        thread_local! {
            static RESOLUTION: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((usize::MAX, 0)) };
        }
        fn resolve(_: &Path, host: &str) -> Result<String, AppError> {
            RESOLUTION.with(|state| {
                let (fail_at, calls) = state.get();
                state.set((fail_at, calls + 1));
                if calls == fail_at {
                    Err(ohno::app_err!("injected host resolution failure at {calls}: {host}"))
                } else {
                    Ok(host.to_owned())
                }
            })
        }
        let ordinary = RegionSpec {
            host: HostSelector::Path("config.toml".to_owned()),
            id: RegionId::new("ordinary"),
            body: "setting = true\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let array = TomlArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("entries"),
                body: "\"required\",\n".to_owned(),
                syntax: CommentSyntax::Hash,
            },
            path: vec!["plugins".to_owned(), "default".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_toml_array_region(array);
        let catalog = if include_owned_file {
            catalog.with_artifact(Artifact::owned_file("owned.txt", "owned\n"))
        } else {
            catalog
        };
        let catalog = catalog
            .with_artifact(Artifact::region(ordinary))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("notes.txt".to_owned()),
                id: RegionId::new("notes"),
                body: "notes\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "ordinary", checksum_str("setting = true\n"));
        manifest.set_region("config.toml", "retired", checksum_str("\"old\",\n"));
        let run = || {
            let mut hosts = HostTextCache {
                resolve,
                read: |_| Ok(None),
                ..HostTextCache::default()
            };
            hosts.set(
                "config.toml",
                concat!(
                    "[plugins]\ndefault = [\n",
                    "# >>> anvil-managed: retired\n\"old\",\n# <<< anvil-managed: retired\n]\n",
                    "# >>> anvil-managed: ordinary\nsetting = true\n# <<< anvil-managed: ordinary\n"
                )
                .to_owned(),
            );
            hosts.set("notes.txt", String::new());
            build_plan_with_hosts(
                repo_root,
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                &manifest,
                &[],
                &catalog,
                &mut hosts,
            )
        };
        RESOLUTION.with(|state| state.set((usize::MAX, 0)));
        let baseline = run().unwrap();
        assert!(baseline.refusals().is_empty(), "{:?}", baseline.refusals());
        let calls = RESOLUTION.with(|state| state.get().1);
        assert!(
            calls > 0,
            "the failure-injection loop must exercise at least one resolution boundary"
        );
        for fail_at in 0..calls {
            RESOLUTION.with(|state| state.set((fail_at, 0)));
            let error = run().unwrap_err().to_string();
            assert!(
                error.contains(&format!("injected host resolution failure at {fail_at}:")),
                "{error}"
            );
            assert_eq!(RESOLUTION.with(|state| state.get().1), fail_at + 1);
        }
    }

    #[test]
    fn owned_file_planning_reads_injected_disk_text_instead_of_composed_region_text() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file("owned.txt", "generated\n"))
            .build()
            .unwrap();
        let mut manifest = Manifest::default();
        manifest.set_file("owned.txt", checksum_str("generated\n"));
        let mut hosts = memory_hosts();
        hosts.set("owned.txt", "generated\n".to_owned());
        hosts.read = |path| {
            assert_eq!(path, Path::new("in-memory-owned-planning").join("owned.txt"));
            Ok(Some("user-edited\n".to_owned()))
        };
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let plan = build_plan_with_hosts(
            Path::new("in-memory-owned-planning"),
            &workspace,
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(plan.items().len(), 1);
        assert_eq!(plan.items()[0].decision, Decision::LeaveAlone);
        hosts.read = |_| Err(ohno::app_err!("owned file read refused"));
        let error = build_plan_with_hosts(
            Path::new("in-memory-owned-planning"),
            &workspace,
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap_err();
        assert_eq!(error.message(), "owned file read refused");
    }

    #[test]
    fn owned_file_host_resolution_failure_is_returned_before_reading() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::owned_file("owned.txt", "generated\n"))
            .build()
            .unwrap();
        let mut hosts = HostTextCache {
            resolve: |_, host| {
                assert_eq!(host, "owned.txt");
                Err(ohno::app_err!("owned host resolution refused"))
            },
            read: |_| panic!("failed host resolution must not read any host"),
            ..HostTextCache::default()
        };
        let error = build_plan_with_hosts(
            Path::new("in-memory-owned-resolution"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "owned host resolution refused");
    }

    #[test]
    fn campaign_regression_array_preflight_propagates_selector_resolution_errors() {
        let ordinary = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("ordinary"),
                body: "setting = true\n".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();
        for catalog in [array_catalog(None, true), ordinary] {
            let mut hosts = HostTextCache {
                resolve: |root, host| {
                    assert_eq!(root, Path::new("scripted-root"));
                    assert_eq!(host, "config.toml");
                    Err(ohno::app_err!("scripted selector resolution failure"))
                },
                ..HostTextCache::default()
            };
            let error = array_host_inputs(
                Path::new("scripted-root"),
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                &Manifest::default(),
                &catalog,
                &mut hosts,
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "scripted selector resolution failure");
            assert_eq!(hosts.texts, HashMap::new());
        }
    }

    fn managed_region_plan(text: Option<&str>, manifest: &Manifest, spec: &RegionSpec) -> (Plan, HostTextCache<'static>) {
        let HostSelector::Path(host) = &spec.host else {
            panic!("the managed-region test helper requires HostSelector::Path");
        };
        let mut hosts = memory_hosts();
        hosts.texts.insert(host.clone(), text.map(str::to_owned));
        hosts.newlines.insert(host.clone(), crate::region::text_newline(text.unwrap_or("")));
        let mut plan = Plan::default();
        push_region_at(
            Path::new("in-memory-managed-region-tests"),
            manifest,
            &mut plan,
            &mut hosts,
            &mut ComposedHosts::default(),
            host,
            spec,
        )
        .unwrap();
        (plan, hosts)
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the cross-host identity scenario; focused catalog and single-host planning tests remain interpreted"
    )]
    fn array_and_plain_regions_can_share_an_id_without_sharing_a_host() {
        let catalog = array_catalog(
            Some(RegionSpec {
                host: HostSelector::Path("other.conf".to_owned()),
                id: RegionId::new("entries"),
                body: "user documentation.\n".to_owned(),
                syntax: CommentSyntax::Hash,
            }),
            true,
        );
        let mut hosts = memory_hosts();
        hosts.set("config.toml", "[plugins]\ndefault = []\n".to_owned());
        hosts.set("other.conf", String::new());
        let plan = build_plan_with_hosts(
            Path::new("in-memory-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(plan.items().len(), 2);
        let outputs = plan
            .items()
            .iter()
            .map(|item| item.spliced_host.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(outputs.iter().filter(|text| text.contains("\"required\",")).count(), 1);
        assert_eq!(outputs.iter().filter(|text| text.contains("user documentation.")).count(), 1);
        assert!(outputs.iter().all(|text| text.contains("# >>> anvil-managed: entries")));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the retirement whitespace matrix; focused TOML splicing and planner lifecycle tests remain interpreted"
    )]
    fn toml_array_retirement_preserves_adjacent_repository_bytes() {
        let catalog = array_catalog(None, true);
        let empty = Catalog::builder(catalog.cli().clone()).build().unwrap();
        for newline in ["\n", "\r\n"] {
            for tail in ["\n\"user\"]\n", "\n\n# user\n\"user\"]", " \t\n\"user\"]\n", "]\n"] {
                let source = format!("[plugins]\ndefault = [\n{tail}").replace('\n', newline);
                let introduced = array_plan(&source, &Manifest::default(), &catalog).unwrap();
                let managed = introduced.items()[0].spliced_host.as_ref().unwrap();
                let manifest = introduced.projected_manifest(&Manifest::default());
                let retired = array_plan(managed, &manifest, &empty).unwrap();
                assert_eq!(retired.items().len(), 1);
                assert_eq!(retired.items()[0].decision, Decision::Remove);
                assert_eq!(retired.items()[0].spliced_host.as_deref(), Some(source.as_str()));
                assert_eq!(retired.projected_manifest(&manifest).regions.len(), 0);
                let emptied = managed.replace(&format!("  \"required\",{newline}"), "");
                let retired_empty = array_plan(&emptied, &manifest, &empty).unwrap();
                assert_eq!(retired_empty.items()[0].spliced_host.as_deref(), Some(source.as_str()));
            }
        }
    }

    #[test]
    fn json_array_plan_lifecycle_preserves_repository_content_and_line_endings() {
        let catalog = json_array_catalog();
        let lf_source = concat!(
            "{\n",
            "  // repository\n",
            "  \"EnlistmentRootPaths\": {\n",
            "    \"SourceRootDirs\": [\"build\\\\Extensions\\\\Anvil\", \"src\"],\n",
            "    \"Other\": true,\n",
            "  },\n",
            "  \"Tail\": 1,\n",
            "}\n",
        );
        let updated_catalog = Catalog::builder(test_cli())
            .with_json_array_region(crate::JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("CloudBuild.json".to_owned()),
                    id: RegionId::new("anvil-source-root"),
                    body: "\"build\\\\Extensions\\\\Updated\",\n".to_owned(),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
            })
            .build()
            .unwrap();
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let newlines: &[&str] = if cfg!(miri) { &["\r\n"] } else { &["\n", "\r\n", "\r"] };
        for &newline in newlines {
            let source = lf_source.replace('\n', newline);
            let introduced = json_array_plan(&source, &Manifest::default(), &catalog).unwrap();
            let managed = introduced.items()[0].spliced_host.as_deref().unwrap();
            assert_eq!(managed.matches("\"build\\\\Extensions\\\\Anvil\"").count(), 1);
            assert!(managed.contains("// repository"));
            assert!(managed.contains("\"src\""));
            assert!(managed.contains("\"Other\": true"));
            assert!(managed.contains("\"Tail\": 1"));
            let stripped = managed.replace(newline, "");
            assert!(!stripped.contains('\r') && !stripped.contains('\n'), "{managed:?}");
            let manifest = introduced.projected_manifest(&Manifest::default());
            assert_eq!(crate::manifest::SCHEMA_VERSION, 3);
            assert_eq!(
                manifest.json_array_paths.values().next(),
                Some(&vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()])
            );

            let updated = json_array_plan(managed, &manifest, &updated_catalog).unwrap();
            let updated_host = updated.items()[0].spliced_host.as_deref().unwrap();
            let updated_manifest = updated.projected_manifest(&manifest);
            assert!(updated_host.contains("\"build\\\\Extensions\\\\Updated\""));
            let stripped = updated_host.replace(newline, "");
            assert!(!stripped.contains('\r') && !stripped.contains('\n'), "{updated_host:?}");

            let retired = json_array_plan(updated_host, &updated_manifest, &empty).unwrap();
            let output = retired.items()[0].spliced_host.as_deref().unwrap();
            assert!(!output.contains("anvil-managed"));
            assert!(!output.contains("\"build\\\\Extensions\\\\Updated\""));
            assert!(output.contains("\"src\""));
            assert!(output.contains("\"Other\": true"));
            assert!(output.contains("\"Tail\": 1"));
            let stripped = output.replace(newline, "");
            assert!(!stripped.contains('\r') && !stripped.contains('\n'), "{output:?}");
            let retired_manifest = retired.projected_manifest(&updated_manifest);
            assert_eq!(retired_manifest.regions.len(), 0);
            assert!(retired_manifest.json_scanner_hosts.is_empty());
            assert_eq!(json_array_plan(output, &retired_manifest, &empty).unwrap().dry_run_exit_code(), 0);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the ownership migration scenario; focused JSON scanner, splicing and lifecycle tests remain interpreted"
    )]
    fn introducing_json_array_retires_legacy_ordinary_region_with_recorded_scanner() {
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_json_array_region(array).build().unwrap();
        let source = concat!(
            "{\n",
            "  /*\n",
            "  // >>> anvil-managed: legacy\n",
            "  */\n",
            "  \"legacy\": true,\n",
            "  /*\n",
            "  // <<< anvil-managed: legacy\n",
            "  */\n",
            "  \"entries\": []\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "legacy", checksum_str("  */\n  \"legacy\": true,\n  /*\n"));
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();
        let projected = plan.projected_manifest(&manifest);

        assert!(!output.contains("\"legacy\": true"));
        assert!(!output.contains("anvil-managed: legacy"));
        assert!(output.contains("\"managed\","));
        assert_eq!(projected.region_checksum("config.json", "legacy"), None);
        let mut hosts = memory_hosts();
        hosts.set("config.json", output);
        hosts.newlines.insert("config.json".to_owned(), "\n");
        let rerun = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &projected,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(rerun.dry_run_exit_code(), 0);
    }

    #[test]
    fn json_array_templates_with_cr_line_endings_round_trip_in_lf_hosts() {
        for body in ["\"one\",\r\"two\",\r", "\"one\",\r\n\"two\",\r"] {
            let catalog = Catalog::builder(test_cli())
                .with_json_array_region(crate::JsonArrayRegionSpec {
                    region: RegionSpec {
                        host: HostSelector::Path("config.json".to_owned()),
                        id: RegionId::new("entries"),
                        body: body.to_owned(),
                        syntax: CommentSyntax::SlashSlash,
                    },
                    path: vec!["entries".to_owned()],
                })
                .build()
                .unwrap();
            let source = "{\n  \"entries\": []\n}\n";
            let mut hosts = memory_hosts();
            hosts.set("config.json", source.to_owned());
            hosts.newlines.insert("config.json".to_owned(), "\n");

            let introduced = build_plan_with_hosts(
                Path::new("in-memory-json-array-tests"),
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                &Manifest::default(),
                &[],
                &catalog,
                &mut hosts,
            )
            .unwrap();
            let output = hosts.cached("config.json").unwrap();
            let manifest = introduced.projected_manifest(&Manifest::default());
            assert!(!output.contains('\r'), "{output:?}");
            let mut hosts = memory_hosts();
            hosts.set("config.json", output);
            hosts.newlines.insert("config.json".to_owned(), "\n");

            let rerun = build_plan_with_hosts(
                Path::new("in-memory-json-array-tests"),
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                &manifest,
                &[],
                &catalog,
                &mut hosts,
            )
            .unwrap();

            assert_eq!(rerun.dry_run_exit_code(), 0);
        }
    }

    #[test]
    fn json_array_invalid_retirement_refuses_before_producing_a_plan() {
        let source = concat!(
            "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[\n",
            "// >>> anvil-managed: anvil-source-root\n",
            "\"build\\\\Extensions\\\\Anvil\",\n",
            "// <<< anvil-managed: anvil-source-root\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region(
            "CloudBuild.json",
            "anvil-source-root",
            checksum_str("  \"build\\\\Extensions\\\\Anvil\",\n"),
        );
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "CloudBuild.json".to_owned(),
                id: "anvil-source-root".to_owned(),
            },
            vec!["EnlistmentRootPaths".to_owned(), "SourceRootDirs".to_owned()],
        );
        let empty = Catalog::builder(test_cli()).build().unwrap();

        let error = json_array_plan(source, &manifest, &empty).unwrap_err().to_string();
        assert!(error.starts_with("Refused JSON array host CloudBuild.json:"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    fn json_array_dotfile_retirement_runs_structural_preflight() {
        let source = concat!(
            "{\"entries\":[\n",
            "// >>> anvil-managed: entries\n",
            "\"managed\",\n",
            "// <<< anvil-managed: entries\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region(".json", "entries", checksum_str("\"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: ".json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set(".json", source.to_owned());
        hosts.newlines.insert(".json".to_owned(), crate::region::text_newline(source));

        let error = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap_err()
        .to_string();

        assert!(error.starts_with("Refused JSON array host .json:"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    fn ordinary_json_region_retirement_does_not_require_strict_json() {
        let spec = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("ordinary"),
            body: "managed\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli()).with_artifact(Artifact::region(spec)).build().unwrap();
        let source = "{\n  'quote\"': true\n}\n";
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));
        let introduced = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let managed = introduced.items()[0].spliced_host.as_deref().unwrap();
        let manifest = introduced.projected_manifest(&Manifest::default());
        assert!(manifest.json_array_paths.is_empty());
        let mut hosts = memory_hosts();
        hosts.set("config.json", managed.to_owned());
        hosts
            .newlines
            .insert("config.json".to_owned(), crate::region::text_newline(managed));
        let synced = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(synced.dry_run_exit_code(), 0);
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("config.json", managed.to_owned());
        hosts
            .newlines
            .insert("config.json".to_owned(), crate::region::text_newline(managed));

        let retired = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(retired.items()[0].decision, Decision::Remove);
        assert_eq!(retired.items()[0].spliced_host.as_deref(), Some(source));
    }

    #[test]
    fn ordinary_region_in_structural_json_host_preserves_block_comment_examples() {
        let ordinary = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": false,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(ordinary))
            .with_json_array_region(array)
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
            "  \"entries\": []\n",
            "}\n",
        );
        let example = concat!(
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": true,\n"));
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));

        let _plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();

        assert!(output.contains(example));
        assert!(output.contains("\"setting\": false,\n"), "{output}");
    }

    #[test]
    fn scanner_only_host_supports_single_quoted_strings_during_update_and_retirement() {
        let settings = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": false,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  'quote\"': true,\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
            "}\n",
        );
        let example = concat!(
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": true,\n"));
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let updated = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let updated_host = hosts.cached("config.json").unwrap();
        let updated_manifest = updated.projected_manifest(&manifest);
        assert!(updated_host.contains("\"setting\": false,\n"));
        assert!(updated_host.contains(example));
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("config.json", updated_host);
        hosts.newlines.insert("config.json".to_owned(), "\n");
        let _retired = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &updated_manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();

        assert!(output.contains(example));
        assert!(!output.contains("\"setting\": false,\n"));
    }

    #[test]
    fn scanner_only_host_refuses_generated_incomplete_lexical_state() {
        let settings = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "/*\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository */\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": true,\n"));
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(plan.refusals().len(), 1);
        assert!(plan.refusals()[0].contains("opening sentinel but no closing sentinel"));
        assert!(plan.refusals()[0].contains("Repair the catalog template"));
        assert_eq!(hosts.cached("config.json").as_deref(), Some(source));
    }

    #[test]
    fn scanner_only_host_repairs_incomplete_lexical_state_inside_tracked_body() {
        let settings = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "  \"setting\": false,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"unterminated\n",
            "  // <<< anvil-managed: settings\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": true,\n"));
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let repaired = hosts.cached("config.json").unwrap();

        assert!(plan.refusals().is_empty(), "{:?}", plan.refusals());
        assert_eq!(plan.items().len(), 2);
        assert_eq!(plan.items()[0].spliced_host.as_deref(), Some(repaired.as_str()));
        assert!(plan.items()[1].json_scanner);
        assert_eq!(repaired.matches("// >>> anvil-managed: settings").count(), 1);
        assert_eq!(repaired.matches("// <<< anvil-managed: settings").count(), 1);
        assert!(repaired.contains("  \"setting\": false,\n"));
        assert!(!repaired.contains("\"unterminated"));
    }

    #[test]
    fn tracked_json_body_repair_requires_json_scanning_and_manifest_ownership() {
        let spec = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": true,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let text = concat!(
            "{\n",
            "// >>> anvil-managed: settings\n",
            "\"unterminated\n",
            "// <<< anvil-managed: settings\n",
            "}\n",
        );

        assert_eq!(
            repair_tracked_json_body_for_scan(&Manifest::default(), "config.json", &spec, HostScanner::Json, text),
            None
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("\"setting\": false,\n"));
        assert_eq!(
            repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Lines, text),
            None
        );
        let repaired = repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Json, text)
            .expect("tracked malformed JSON body is replaced with the catalog body");
        assert!(repaired.contains("\"setting\": true,\n"));
        assert!(!repaired.contains("\"unterminated"));
        assert_eq!(
            repair_tracked_json_body_for_scan(&manifest, "config.json", &spec, HostScanner::Json, &repaired),
            None
        );
    }

    #[test]
    fn retained_json_scanner_host_refuses_hash_comment_regions() {
        let region = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "setting = true\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(region))
            .build()
            .unwrap();
        let source = "{\n  'json5': true\n}\n";
        let mut manifest = Manifest::default();
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let standalone = Manifest::default();
        for previous in [&manifest, &standalone] {
            let mut hosts = memory_hosts();
            hosts.set("config.json", source.to_owned());
            hosts.newlines.insert("config.json".to_owned(), "\n");

            let plan = build_plan_with_hosts(
                Path::new("in-memory-json-region-tests"),
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                previous,
                &[],
                &catalog,
                &mut hosts,
            )
            .unwrap();

            if previous.json_scanner_hosts.is_empty() {
                assert_eq!(plan.refusals().len(), 0);
            } else {
                assert_eq!(plan.refusals().len(), 1);
                assert!(plan.refusals()[0].contains("must use slash-slash comment markers"));
                assert_eq!(hosts.cached("config.json").as_deref(), Some(source));
            }
        }
    }

    #[test]
    fn scanner_only_host_refuses_unterminated_block_comment_for_update_and_retirement() {
        let settings = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": false,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings))
            .build()
            .unwrap();
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": true,\n"));
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        for (source, diagnostic) in [
            (
                concat!(
                    "{\n",
                    "  /* unterminated repository comment\n",
                    "  // >>> anvil-managed: settings\n",
                    "  \"setting\": true,\n",
                    "  // <<< anvil-managed: settings\n",
                    "}\n",
                ),
                "unterminated block comment",
            ),
            (
                concat!(
                    "{\n",
                    "  'broken\n",
                    "  // >>> anvil-managed: settings\n",
                    "  \"setting\": true,\n",
                    "  // <<< anvil-managed: settings\n",
                    "  string': true\n",
                    "}\n",
                ),
                "unescaped line ending inside a quoted string",
            ),
        ] {
            for target_catalog in [&catalog, &empty] {
                let mut hosts = memory_hosts();
                hosts.set("config.json", source.to_owned());
                hosts.newlines.insert("config.json".to_owned(), "\n");

                let plan = build_plan_with_hosts(
                    Path::new("in-memory-json-region-tests"),
                    &Workspace {
                        members: Vec::new(),
                        manifest_relpath: "Cargo.toml".to_owned(),
                        has_workspace_table: false,
                    },
                    &manifest,
                    &[],
                    target_catalog,
                    &mut hosts,
                )
                .unwrap();
                let projected = plan.projected_manifest(&manifest);

                assert_eq!(plan.refusals().len(), 1);
                assert!(plan.refusals()[0].contains(diagnostic), "{:?}", plan.refusals());
                assert_eq!(hosts.cached("config.json").as_deref(), Some(source));
                assert_eq!(
                    projected.region_checksum("config.json", "settings"),
                    manifest.region_checksum("config.json", "settings")
                );
                assert!(projected.json_scanner_hosts.contains("config.json"));
            }
        }
    }

    #[test]
    fn ordinary_region_round_trips_in_bare_cr_structural_json_host() {
        let ordinary = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": true,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(ordinary))
            .with_json_array_region(array)
            .build()
            .unwrap();
        let source = concat!(
            "{\r",
            "  // >>> anvil-managed: settings\r",
            "  // <<< anvil-managed: settings\r",
            "  \"entries\": []\r",
            "}\r",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str(""));
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\r");

        let introduced = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();
        let projected = introduced.projected_manifest(&manifest);
        assert!(!output.contains('\n'));
        let expected_checksum = checksum_str("\"setting\": true,\r");
        assert_eq!(
            projected.region_checksum("config.json", "settings"),
            Some(expected_checksum.as_str()),
            "{output:?}"
        );
        let region = HostScanner::Json
            .find(&output, "settings", CommentSyntax::SlashSlash)
            .unwrap()
            .unwrap();
        assert_eq!(checksum_str(region.body_str()), expected_checksum, "{output:?}");
        let entries = HostScanner::Json
            .find(&output, "entries", CommentSyntax::SlashSlash)
            .unwrap()
            .unwrap();
        assert_eq!(
            projected.region_checksum("config.json", "entries"),
            Some(checksum_str(entries.body_str()).as_str()),
            "{output:?}"
        );
        let mut hosts = memory_hosts();
        hosts.set("config.json", output);
        hosts.newlines.insert("config.json".to_owned(), "\r");

        let rerun = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &projected,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(rerun.dry_run_exit_code(), 0);
    }

    #[test]
    fn json_array_invalid_retirement_resolves_repeated_separators() {
        let source = concat!(
            "{\"entries\":[\n",
            "// >>> anvil-managed: entries\n",
            "\"managed\",\n",
            "// <<< anvil-managed: entries\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("a//config.json", "entries", checksum_str("\"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "a//config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("a/config.json", source.to_owned());
        hosts
            .newlines
            .insert("a/config.json".to_owned(), crate::region::text_newline(source));

        let error = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap_err()
        .to_string();

        assert!(error.starts_with("Refused JSON array host a/config.json:"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    fn redundant_json_marker_plan(catalog: &Catalog) -> (Plan, HostTextCache<'static>) {
        let source = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "entries", checksum_str("    \"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));
        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            catalog,
            &mut hosts,
        )
        .unwrap();
        (plan, hosts)
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain preflight repair orchestration; focused marker repair and JSON lifecycle tests remain interpreted"
    )]
    fn json_array_live_region_repairs_redundant_marker_before_preflight() {
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_json_array_region(array).build().unwrap();

        let (plan, hosts) = redundant_json_marker_plan(&catalog);
        let output = hosts.cached("config.json").unwrap();

        assert_eq!(plan.refusals().len(), 0);
        assert_eq!(output.matches("// >>> anvil-managed: entries").count(), 1);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain preflight repair orchestration; focused marker repair and JSON lifecycle tests remain interpreted"
    )]
    fn json_array_retirement_repairs_redundant_marker_before_preflight() {
        let empty = Catalog::builder(test_cli()).build().unwrap();

        let (plan, hosts) = redundant_json_marker_plan(&empty);
        let output = hosts.cached("config.json").unwrap();

        assert_eq!(plan.refusals().len(), 0);
        assert!(!output.contains("anvil-managed: entries"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain multi-region preflight coalescing; focused preflight and marker-repair tests remain interpreted"
    )]
    fn json_array_preflight_coalesces_repairs_for_multiple_regions() {
        let mut builder = Catalog::builder(test_cli());
        let mut manifest = Manifest::default();
        for id in ["a", "b"] {
            builder = builder.with_json_array_region(crate::JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("config.json".to_owned()),
                    id: RegionId::new(id),
                    body: format!("\"{id}\",\n"),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec![id.to_owned()],
            });
            manifest.set_region("config.json", id, checksum_str(&format!("    \"{id}\",\n")));
            manifest.json_array_paths.insert(
                crate::manifest::RegionKey {
                    host: "config.json".to_owned(),
                    id: id.to_owned(),
                },
                vec![id.to_owned()],
            );
        }
        let catalog = builder.build().unwrap();
        let source = concat!(
            "{\n",
            "  \"a\": [\n",
            "    // >>> anvil-managed: a\n",
            "    // >>> anvil-managed: a\n",
            "    \"a\",\n",
            "    // <<< anvil-managed: a\n",
            "  ],\n",
            "  \"b\": [\n",
            "    // >>> anvil-managed: b\n",
            "    // >>> anvil-managed: b\n",
            "    \"b\",\n",
            "    // <<< anvil-managed: b\n",
            "  ]\n",
            "}\n",
        );
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();

        assert_eq!(plan.refusals().len(), 0);
        assert_eq!(output.matches("// >>> anvil-managed: a").count(), 1);
        assert_eq!(output.matches("// >>> anvil-managed: b").count(), 1);
    }

    #[test]
    fn json_array_lifecycle_preserves_block_comment_after_bare_cr_line_comment() {
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_json_array_region(array).build().unwrap();
        let source = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    \"managed\",\n",
            "    // repository\r",
            "    /* example:\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "    */\n",
            "  ]\n",
            "}\n",
        );
        let example = concat!(
            "    // repository\r",
            "    /* example:\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "    */\n",
        );
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));
        let introduced = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let managed = hosts.cached("config.json").unwrap();
        assert!(managed.contains(example));
        let manifest = introduced.projected_manifest(&Manifest::default());
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let newline = crate::region::text_newline(&managed);
        let mut hosts = memory_hosts();
        hosts.set("config.json", managed);
        hosts.newlines.insert("config.json".to_owned(), newline);

        let _retired = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();

        assert!(output.contains(example));
    }

    fn misplaced_json_array_retirement_error(source: &str) -> String {
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "entries", checksum_str(""));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));

        build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap_err()
        .to_string()
    }

    #[test]
    fn json_array_retirement_refuses_empty_markers_moved_outside_arrays() {
        let error = misplaced_json_array_retirement_error(concat!(
            "{\n",
            "  \"entries\": [],\n",
            "  // >>> anvil-managed: entries\n",
            "  // <<< anvil-managed: entries\n",
            "  \"tail\": true\n",
            "}\n",
        ));

        assert!(error.contains("outside its recorded JSON array"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    fn json_array_retirement_refuses_empty_markers_moved_to_another_array() {
        let error = misplaced_json_array_retirement_error(concat!(
            "{\n",
            "  \"entries\": [],\n",
            "  \"other\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        ));

        assert!(error.contains("outside its recorded JSON array"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    fn ordinary_reintroduction_refuses_markers_outside_retained_json_array() {
        let source = "{\"entries\":[]}\n";
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "entries", checksum_str(""));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: String::new(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let error = build_plan_with_hosts(
            Path::new("in-memory-json-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("outside its recorded JSON array"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    fn ordinary_region_retirement_in_structural_json_host_preserves_block_comment_examples() {
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli()).with_json_array_region(array).build().unwrap();
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        let example = concat!(
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": true,\n"));
        manifest.set_region("config.json", "entries", checksum_str("    \"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));

        let _plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("config.json").unwrap();

        assert!(output.contains(example));
        assert_eq!(output.matches("// >>> anvil-managed: settings").count(), 1);
        assert_eq!(output.matches("// <<< anvil-managed: settings").count(), 1);
        assert!(!output.contains("\"setting\": true,\n"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain scanner-provenance policy; focused scanner and region-preservation tests remain interpreted"
    )]
    fn edited_region_keeps_host_scanner_with_empty_catalog() {
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": \"edited\",\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        let example = concat!(
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": original,\n"));
        manifest.set_region("config.json", "entries", checksum_str("    \"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        manifest.json_scanner_hosts.insert("config.json".to_owned());
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let retired = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap();
        let retired_host = hosts.cached("config.json").unwrap();
        let projected = retired.projected_manifest(&manifest);
        assert_eq!(retired.refusals().len(), 1);
        assert!(projected.json_scanner_hosts.contains("config.json"));
        assert!(retired_host.contains(example));
        let mut hosts = memory_hosts();
        hosts.set("config.json", retired_host);
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let rerun = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &projected,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(rerun.refusals().len(), 1);
        assert!(hosts.cached("config.json").unwrap().contains(example));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain scanner-provenance retirement policy; focused scanner and JSON lifecycle tests remain interpreted"
    )]
    fn ordinary_region_keeps_json_scanner_after_final_array_retirement() {
        let settings = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": false,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        let example = concat!(
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "settings", checksum_str("  \"setting\": original,\n"));
        manifest.set_region("config.json", "entries", checksum_str("    \"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut hosts = case_renamed_json_hosts();
        hosts.set("Config.json", source.to_owned());
        hosts.newlines.insert("Config.json".to_owned(), crate::region::text_newline(source));

        let retirement = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let retired = hosts.cached("Config.json").unwrap();
        let projected = retirement.projected_manifest(&manifest);
        assert!(projected.json_array_paths.is_empty());
        assert!(projected.json_scanner_hosts.contains("Config.json"));
        let recorded_settings = checksum_str("  \"setting\": original,\n");
        assert_eq!(
            projected.region_checksum("Config.json", "settings"),
            Some(recorded_settings.as_str())
        );
        assert_eq!(retirement.refusals().len(), 1);
        assert!(retired.contains(example));
        let permissive = retired.replacen("{\n", "{\n  'json5': true,\n", 1);
        let newline = crate::region::text_newline(&permissive);
        let mut hosts = case_renamed_json_hosts();
        hosts.set("Config.json", permissive);
        hosts.newlines.insert("Config.json".to_owned(), newline);

        let rerun = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &projected,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let output = hosts.cached("Config.json").unwrap();

        assert_eq!(rerun.refusals().len(), 1);
        assert!(output.contains(example));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain renamed-selector provenance; focused selector, scanner and planning tests remain interpreted"
    )]
    fn case_renamed_structural_region_keeps_selector_when_catalog_becomes_ordinary() {
        let ordinary = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("entries"),
            body: "\"managed\",\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(ordinary))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "entries", checksum_str("    \"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut hosts = case_renamed_json_hosts();
        hosts.set("Config.json", source.to_owned());
        hosts.newlines.insert("Config.json".to_owned(), "\n");

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let projected = plan.projected_manifest(&manifest);
        let renamed_key = crate::manifest::RegionKey {
            host: "Config.json".to_owned(),
            id: "entries".to_owned(),
        };
        assert_eq!(projected.json_array_paths.get(&renamed_key), Some(&vec!["entries".to_owned()]));
        let malformed = source.trim_end_matches("}\n");
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = case_renamed_json_hosts();
        hosts.set("Config.json", malformed.to_owned());
        hosts.newlines.insert("Config.json".to_owned(), "\n");

        let error = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &projected,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap_err()
        .to_string();

        assert!(error.starts_with("Refused JSON array host Config.json:"), "{error}");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain refused-region scanner policy; focused scanner, refusal and retirement tests remain interpreted"
    )]
    fn untracked_refused_region_keeps_host_scanner_after_array_retirement() {
        let settings = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"setting\": false,\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let initial_catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings.clone()))
            .with_json_array_region(array)
            .build()
            .unwrap();
        let settings_only = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(settings))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
            "  \"entries\": []\n",
            "}\n",
        );
        let example = concat!(
            "  /* repository example:\n",
            "  // >>> anvil-managed: settings\n",
            "  \"example\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  */\n",
        );
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), crate::region::text_newline(source));
        let adopted = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &Manifest::default(),
            &[],
            &initial_catalog,
            &mut hosts,
        )
        .unwrap();
        let adopted_host = hosts.cached("config.json").unwrap();
        let adopted_manifest = adopted.projected_manifest(&Manifest::default());
        assert_eq!(adopted.refusals().len(), 1);
        assert_eq!(adopted_manifest.region_checksum("config.json", "settings"), None);
        assert!(adopted_manifest.json_scanner_hosts.contains("config.json"));
        assert!(adopted_host.contains(example));
        let mut hosts = memory_hosts();
        hosts.set("config.json", adopted_host);
        hosts.newlines.insert("config.json".to_owned(), "\n");
        let retired = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &adopted_manifest,
            &[],
            &settings_only,
            &mut hosts,
        )
        .unwrap();
        let retired_host = hosts.cached("config.json").unwrap();
        let retired_manifest = retired.projected_manifest(&adopted_manifest);
        assert!(retired_manifest.json_array_paths.is_empty());
        assert!(retired_manifest.json_scanner_hosts.contains("config.json"));
        assert!(retired_host.contains(example));
        let mut hosts = memory_hosts();
        hosts.set("config.json", retired_host);
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let rerun = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &retired_manifest,
            &[],
            &settings_only,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(rerun.refusals().len(), 1);
        assert!(hosts.cached("config.json").unwrap().contains(example));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the neighbor-order policy matrix; focused JSON duplicate validation and splicing tests remain interpreted"
    )]
    fn json_array_required_entries_refuse_later_neighbor_duplicates_in_both_orders() {
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("CloudBuild.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let neighbor = RegionSpec {
            host: HostSelector::Path("CloudBuild.json".to_owned()),
            id: RegionId::new("settings"),
            body: "\"managed\",\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let source = concat!(
            "{\"entries\":[\n",
            "// >>> anvil-managed: settings\n",
            "\"old\",\n",
            "// <<< anvil-managed: settings\n",
            "]}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("CloudBuild.json", "settings", checksum_str("\"old\",\n"));
        for array_first in [false, true] {
            let mut builder = Catalog::builder(test_cli());
            if array_first {
                builder = builder.with_json_array_region(array.clone());
            }

            builder = builder.with_artifact(Artifact::region(neighbor.clone()));
            if !array_first {
                builder = builder.with_json_array_region(array.clone());
            }
            let error = json_array_plan(source, &manifest, &builder.build().unwrap())
                .unwrap_err()
                .to_string();
            assert!(error.contains("required JSON array entry \"managed\""), "{error}");
            assert!(error.contains("No plan was produced; no files were changed"), "{error}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain cross-region visibility policy; focused JSON lexical, marker and splicing tests remain interpreted"
    )]
    fn json_array_required_entries_refuse_neighbor_that_hides_structural_region() {
        let neighbor = RegionSpec {
            host: HostSelector::Path("config.json".to_owned()),
            id: RegionId::new("neighbor"),
            body: "// <<< anvil-managed: neighbor\n/*\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let array = crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("config.json".to_owned()),
                id: RegionId::new("entries"),
                body: "\"managed\",\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec!["entries".to_owned()],
        };
        let catalog = Catalog::builder(test_cli())
            .with_json_array_region(array)
            .with_artifact(Artifact::region(neighbor))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  \"entries\": [\n",
            "    // >>> anvil-managed: neighbor\n",
            "    // <<< anvil-managed: neighbor\n",
            "    // >>> anvil-managed: entries\n",
            "    \"managed\",\n",
            "    // <<< anvil-managed: entries\n",
            "    /* repository */\n",
            "  ]\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("config.json", "neighbor", checksum_str(""));
        manifest.set_region("config.json", "entries", checksum_str("    \"managed\",\n"));
        manifest.json_array_paths.insert(
            crate::manifest::RegionKey {
                host: "config.json".to_owned(),
                id: "entries".to_owned(),
            },
            vec!["entries".to_owned()],
        );
        let mut hosts = memory_hosts();
        hosts.set("config.json", source.to_owned());
        hosts.newlines.insert("config.json".to_owned(), "\n");

        let plan = build_plan_with_hosts(
            Path::new("in-memory-json-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(plan.refusals().len(), 1);
        assert!(plan.refusals()[0].contains("generated region body is not preserved"));
        assert_eq!(hosts.cached("config.json").as_deref(), Some(source));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain requirement application ordering; focused JSON validation and planner lifecycle tests remain interpreted"
    )]
    fn json_array_updates_activate_requirements_in_application_order() {
        let array = |id: &'static str, path: &'static str, value: &str| crate::JsonArrayRegionSpec {
            region: RegionSpec {
                host: HostSelector::Path("CloudBuild.json".to_owned()),
                id: RegionId::new(id),
                body: format!("\"{value}\",\n"),
                syntax: CommentSyntax::SlashSlash,
            },
            path: vec![path.to_owned()],
        };
        let source = concat!(
            "{\n",
            "  \"a\": [\n",
            "  // >>> anvil-managed: a\n",
            "  \"old-a\",\n",
            "  // <<< anvil-managed: a\n",
            "  ],\n",
            "  \"b\": [\n",
            "  // >>> anvil-managed: b\n",
            "  \"old-b\",\n",
            "  // <<< anvil-managed: b\n",
            "  ]\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("CloudBuild.json", "a", checksum_str("  \"old-a\",\n"));
        manifest.set_region("CloudBuild.json", "b", checksum_str("  \"old-b\",\n"));
        for reverse in [false, true] {
            let mut builder = Catalog::builder(test_cli());
            let specs = [array("a", "a", "new-a"), array("b", "b", "new-b")];
            for spec in if reverse {
                specs.into_iter().rev().collect::<Vec<_>>()
            } else {
                specs.into_iter().collect::<Vec<_>>()
            } {
                builder = builder.with_json_array_region(spec);
            }
            let plan = json_array_plan(source, &manifest, &builder.build().unwrap()).unwrap();
            let output = plan
                .items()
                .iter()
                .filter_map(|item| item.spliced_host.as_deref())
                .next_back()
                .unwrap();
            assert_eq!(output.matches("\"new-a\"").count(), 1);
            assert_eq!(output.matches("\"new-b\"").count(), 1);
            assert!(!output.contains("\"old-a\""));
            assert!(!output.contains("\"old-b\""));
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain region/requirement application ordering; focused JSON validation and planner lifecycle tests remain interpreted"
    )]
    fn ordinary_region_may_update_before_independent_json_array_requirement() {
        let source = concat!(
            "{\n",
            "  // >>> anvil-managed: settings\n",
            "  \"setting\": false,\n",
            "  // <<< anvil-managed: settings\n",
            "  \"entries\": [\n",
            "  // >>> anvil-managed: entries\n",
            "  \"old\",\n",
            "  // <<< anvil-managed: entries\n",
            "  ]\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("CloudBuild.json", "settings", checksum_str("  \"setting\": false,\n"));
        manifest.set_region("CloudBuild.json", "entries", checksum_str("  \"old\",\n"));
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("CloudBuild.json".to_owned()),
                id: RegionId::new("settings"),
                body: "\"setting\": true,\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .with_json_array_region(crate::JsonArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path("CloudBuild.json".to_owned()),
                    id: RegionId::new("entries"),
                    body: "\"new\",\n".to_owned(),
                    syntax: CommentSyntax::SlashSlash,
                },
                path: vec!["entries".to_owned()],
            })
            .build()
            .unwrap();

        let plan = json_array_plan(source, &manifest, &catalog).unwrap();
        let output = plan
            .items()
            .iter()
            .filter_map(|item| item.spliced_host.as_deref())
            .next_back()
            .unwrap();
        assert!(output.contains("\"setting\": true"));
        assert_eq!(output.matches("\"new\"").count(), 1);
        assert!(!output.contains("\"old\""));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain cross-region refusal policy; focused JSON duplicate validation and splicing tests remain interpreted"
    )]
    fn json_array_plan_refuses_neighbor_that_introduces_duplicate_properties() {
        let catalog = json_array_catalog()
            .into_builder()
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("CloudBuild.json".to_owned()),
                id: RegionId::new("settings"),
                body: "\"flag\": true,\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  \"EnlistmentRootPaths\": {\"SourceRootDirs\": []},\n",
            "  // >>> anvil-managed: settings\n",
            "  \"old\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  \"flag\": false\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("CloudBuild.json", "settings", checksum_str("  \"old\": true,\n"));

        let error = json_array_plan(source, &manifest, &catalog).unwrap_err().to_string();

        assert!(
            error.contains("JSON object property \"flag\" occurs more than once, so array ownership is ambiguous"),
            "{error}"
        );
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain cross-region refusal policy; focused JSON marker validation and splicing tests remain interpreted"
    )]
    fn json_array_plan_refuses_neighbor_that_introduces_nested_markers() {
        let catalog = json_array_catalog()
            .into_builder()
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("CloudBuild.json".to_owned()),
                id: RegionId::new("settings"),
                body: concat!(
                    "// >>> anvil-managed: nested\n",
                    "\"flag\": true,\n",
                    "// <<< anvil-managed: nested\n",
                )
                .to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap();
        let source = concat!(
            "{\n",
            "  \"EnlistmentRootPaths\": {\"SourceRootDirs\": []},\n",
            "  // >>> anvil-managed: settings\n",
            "  \"old\": true,\n",
            "  // <<< anvil-managed: settings\n",
            "  \"tail\": false\n",
            "}\n",
        );
        let mut manifest = Manifest::default();
        manifest.set_region("CloudBuild.json", "settings", checksum_str("  \"old\": true,\n"));

        let error = json_array_plan(source, &manifest, &catalog).unwrap_err().to_string();

        assert!(error.contains("duplicate or nested opening sentinel"), "{error}");
        assert!(error.contains("No plan was produced; no files were changed"), "{error}");
    }

    #[test]
    fn json_array_plan_refuses_existing_whole_file_ownership() {
        let source = "{\"EnlistmentRootPaths\":{\"SourceRootDirs\":[]}}\n";
        let mut manifest = Manifest::default();
        manifest.files.insert("CloudBuild.json".to_owned(), checksum_str(source));

        assert_eq!(
            json_array_plan(source, &manifest, &json_array_catalog()).unwrap_err().to_string(),
            "retire whole-file ownership separately before managing JSON array entries: CloudBuild.json"
        );
    }

    #[test]
    fn toml_array_preflight_leaves_live_ordinary_hosts_alone() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("config.toml".to_owned()),
                id: RegionId::new("settings"),
                body: "setting = true\n".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "settings", checksum_str("setting = true\n"));
        for text in ["setting = true\n", "not valid TOML\n"] {
            let mut hosts = memory_hosts();
            hosts.set("config.toml", text.to_owned());
            let (paths, originals) = array_host_inputs(
                Path::new("in-memory-array-tests"),
                &Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
                &manifest,
                &catalog,
                &mut hosts,
            )
            .unwrap();
            assert_eq!(paths, ArrayHosts::new());
            assert_eq!(originals, HashMap::new());
        }
    }

    #[test]
    fn toml_array_invalid_retirement_refuses_before_producing_a_plan() {
        let source = "[plugins]\ndefault = [\n# >>> anvil-managed: entries\n\"required\",\n# <<< anvil-managed: entries\n";
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "entries", checksum_str("\"required\",\n"));
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let refusal = crate::emit::toml_array_region::existing_array_paths(source).unwrap_err();
        assert_eq!(
            array_plan(source, &manifest, &empty).unwrap_err().to_string(),
            toml_array_plan_refusal("config.toml", &refusal).to_string()
        );
        // A declared array without historical ownership must also refuse at preflight.
        let catalog = array_catalog(None, true);
        assert_eq!(
            array_plan(source, &Manifest::default(), &catalog).unwrap_err().to_string(),
            toml_array_plan_refusal("config.toml", &refusal).to_string()
        );
    }

    #[test]
    fn toml_array_dotfile_retirement_runs_structural_preflight() {
        let source = "[plugins]\ndefault = [\n# >>> anvil-managed: entries\n\"required\",\n# <<< anvil-managed: entries\n";
        let mut manifest = Manifest::default();
        manifest.set_region("dir/.ToML", "entries", checksum_str("\"required\",\n"));
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let mut hosts = memory_hosts();
        hosts.set("dir/.ToML", source.to_owned());
        hosts.newlines.insert("dir/.ToML".to_owned(), "\n");
        let refusal = crate::emit::toml_array_region::existing_array_paths(source).unwrap_err();

        let error = build_plan_with_hosts(
            Path::new("in-memory-array-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &empty,
            &mut hosts,
        )
        .unwrap_err()
        .to_string();

        assert_eq!(error, toml_array_plan_refusal("dir/.ToML", &refusal).to_string());
    }

    #[test]
    fn toml_array_plan_lifecycle_preserves_repository_and_schema_one() {
        let catalog = array_catalog(None, true);
        let source = "# user\n[plugins]\ndefault = ['required', \"user\", { option = true }]\n";
        let expected = "# user\n[plugins]\ndefault = [\n  # >>> anvil-managed: entries\n  \"required\",\n  # <<< anvil-managed: entries\n \"user\", { option = true }]\n";
        let plan = array_plan(source, &Manifest::default(), &catalog).unwrap();
        assert_eq!(plan.items().len(), 1);
        assert_eq!(plan.items()[0].spliced_host.as_deref(), Some(expected));
        assert_eq!(plan.dry_run_exit_code(), 1);
        let manifest = plan.projected_manifest(&Manifest::default());
        assert_eq!(crate::manifest::SCHEMA_VERSION, 3);
        assert_eq!(manifest.regions.len(), 1);
        let plan = array_plan(expected, &manifest, &catalog).unwrap();
        assert_eq!(plan.items()[0].decision, Decision::InSync);
        assert_eq!(plan.dry_run_exit_code(), 0);
        let empty = Catalog::builder(catalog.cli().clone()).build().unwrap();
        let plan = array_plan(expected, &manifest, &empty).unwrap();
        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some("# user\n[plugins]\ndefault = [\n \"user\", { option = true }]\n")
        );
        assert_eq!(plan.projected_manifest(&manifest).regions.len(), 0);
        let edited = expected.replace("\"required\"", "\"edited\"");
        assert_eq!(
            array_plan(&edited, &manifest, &catalog).unwrap_err().to_string(),
            "Refused TOML array host config.toml: the managed region contains edits that do not match its last render or the current template. Restore its generated content, or empty its body to regenerate it; keep user settings outside the sentinels. No plan was produced; no files were changed. The body between the sentinels is anvil's to write, and it will not overwrite changes it did not make. Settings that must survive belong outside the sentinels, where anvil never touches them."
        );
        let plan = array_plan(&edited, &manifest, &empty).unwrap();
        assert_ne!(plan.refusals().len(), 0);
        assert_eq!(plan.projected_manifest(&manifest), manifest);
        assert!(plan.items().iter().all(|item| item.spliced_host.is_none()));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain both neighbor orders; focused TOML splicing and planner lifecycle tests remain interpreted"
    )]
    fn toml_array_plan_allows_independent_neighbors_in_either_order() {
        let source =
            "[plugins]\ndefault = [\"user\"]\n\n# >>> anvil-managed: settings\n[settings]\nmode = true\n# <<< anvil-managed: settings\n";
        let expected = "[plugins]\ndefault = [\n  # >>> anvil-managed: entries\n  \"required\",\n  # <<< anvil-managed: entries\n\"user\"]\n\n# >>> anvil-managed: settings\n[settings]\nmode = false\n# <<< anvil-managed: settings\n";
        let neighbor = RegionSpec {
            host: HostSelector::Path("config.toml".to_owned()),
            id: RegionId::new("settings"),
            body: "[settings]\nmode = false\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "settings", checksum_str("[settings]\nmode = true\n"));
        for array_first in [false, true] {
            let catalog = array_catalog(Some(neighbor.clone()), array_first);
            let plan = array_plan(source, &manifest, &catalog).unwrap();
            assert_eq!(plan.refusals(), &[] as &[String]);
            assert_eq!(
                plan.items().iter().filter_map(|item| item.spliced_host.as_deref()).next_back(),
                Some(expected)
            );
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the multi-deletion adoption matrix; focused Unicode, TOML adoption and planner lifecycle tests remain interpreted"
    )]
    fn survivor_table_adoption_preserves_arrays_between_multiple_deletions() {
        for (source, body) in [
            (
                "[first]\nmode = true\n[plugins]\ndefault = [\"user\"]\n[last]\nmode = true\n",
                "[first]\nmode = true\n[last]\nmode = true\n",
            ),
            (
                "first = true\nplugins.default = [\"user\"]\nlast = true\n",
                "first = true\nlast = true\n",
            ),
        ] {
            for newline in ["\n", "\r\n"] {
                let source = format!("# café\n{source}").replace('\n', newline);
                let neighbor = RegionSpec {
                    host: HostSelector::Path("config.toml".to_owned()),
                    id: RegionId::new("settings"),
                    body: body.to_owned(),
                    syntax: CommentSyntax::Hash,
                };
                for array_first in [false, true] {
                    let catalog = array_catalog(Some(neighbor.clone()), array_first);
                    let plan = array_plan(&source, &Manifest::default(), &catalog).unwrap();
                    assert_eq!(plan.refusals().len(), 0);
                    let final_host = plan
                        .items()
                        .iter()
                        .filter_map(|item| item.spliced_host.as_deref())
                        .next_back()
                        .unwrap();
                    let document = final_host.parse::<toml_edit::DocumentMut>().unwrap();
                    let entries = document["plugins"]["default"].as_array().unwrap();
                    assert_eq!(entries.len(), 2);
                    assert_eq!(entries.get(0).unwrap().as_str(), Some("required"));
                    assert_eq!(entries.get(1).unwrap().as_str(), Some("user"));
                    assert!(final_host.starts_with(&format!("# café{newline}")));
                    let manifest = plan.projected_manifest(&Manifest::default());
                    assert_eq!(array_plan(final_host, &manifest, &catalog).unwrap().dry_run_exit_code(), 0);
                }
            }
        }
    }

    thread_local! {
        pub(super) static ADOPTION_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain adoption error publication ordering; focused adoption, refusal and planner tests remain interpreted"
    )]
    fn survivor_parent_table_adoption_returns_its_array_dependency_error_before_publication() {
        struct Restore(usize);
        impl Drop for Restore {
            fn drop(&mut self) {
                ADOPTION_CHECKS.set(self.0);
            }
        }
        let _restore = Restore(ADOPTION_CHECKS.replace(0));
        let source = "[plugins]\ndefault = [\n# >>> anvil-managed: orphan\n\"user\",\n# <<< anvil-managed: orphan\n]\n";
        let neighbor = RegionSpec {
            host: HostSelector::Path("config.toml".to_owned()),
            id: RegionId::new(DELTA_REGION_ID),
            body: "[plugins]\nmode = true\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(neighbor))
            .build()
            .unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "orphan", checksum_str("\"user\",\n"));
        let error = array_plan(source, &manifest, &catalog).unwrap_err();
        assert_eq!(ADOPTION_CHECKS.get(), 1);
        assert!(error.to_string().contains("Refused TOML array host config.toml"), "{error}");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain both adoption orders and retirement; focused TOML adoption and planner lifecycle tests remain interpreted"
    )]
    fn toml_array_neighbor_adoption_preserves_the_array_between_edits() {
        let source = "[settings]\nmode = true\n\n[plugins]\ndefault = [\"user\"]\n";
        let expected = "[plugins]\ndefault = [\n  # >>> anvil-managed: entries\n  \"required\",\n  # <<< anvil-managed: entries\n\"user\"]\n\n# >>> anvil-managed: settings\n[settings]\nmode = true\n# <<< anvil-managed: settings\n";
        let neighbor = RegionSpec {
            host: HostSelector::Path("config.toml".to_owned()),
            id: RegionId::new("settings"),
            body: "[settings]\nmode = true\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        for array_first in [false, true] {
            let catalog = array_catalog(Some(neighbor.clone()), array_first);
            let plan = array_plan(source, &Manifest::default(), &catalog).unwrap();
            assert_eq!(plan.refusals().len(), 0);
            assert_eq!(
                plan.items().iter().filter_map(|item| item.spliced_host.as_deref()).next_back(),
                Some(expected)
            );
            let manifest = plan.projected_manifest(&Manifest::default());
            let synced = array_plan(expected, &manifest, &catalog).unwrap();
            assert_eq!(synced.dry_run_exit_code(), 0);
            let retired = array_plan(expected, &manifest, &array_catalog(None, array_first)).unwrap();
            assert_eq!(
                retired.items().iter().filter_map(|item| item.spliced_host.as_deref()).next_back(),
                Some(
                    "[plugins]\ndefault = [\n  # >>> anvil-managed: entries\n  \"required\",\n  # <<< anvil-managed: entries\n\"user\"]\n"
                )
            );
        }
    }

    #[test]
    fn toml_array_plan_refuses_existing_whole_file_ownership() {
        let mut manifest = Manifest::default();
        manifest
            .files
            .insert("config.toml".to_owned(), checksum_str("[plugins]\ndefault = []\n"));
        assert_eq!(
            array_plan("[plugins]\ndefault = []\n", &manifest, &array_catalog(None, true))
                .unwrap_err()
                .to_string(),
            "retire whole-file ownership separately before managing TOML array entries: config.toml"
        );
    }

    #[test]
    fn array_plan_refusal_preserves_guidance_without_partial_apply_advice() {
        for (remedy, expected) in [
            (
                RefusalRemedy::ArrayShape,
                "Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.",
            ),
            (
                RefusalRemedy::ArrayScaffold,
                "Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.",
            ),
            (
                RefusalRemedy::ArrayDependency,
                "Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.",
            ),
            (
                RefusalRemedy::EnclosingOwnership,
                "Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.",
            ),
            (
                RefusalRemedy::MisplacedArrayMarkers,
                "Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.",
            ),
            (
                RefusalRemedy::InvalidGeneratedToml,
                "The generated region is invalid TOML even without repository content. Repair the catalog template that renders this region before retrying.",
            ),
            (
                RefusalRemedy::InvalidGeneratedJson,
                "The generated region is invalid JSON even without repository content. Repair the catalog template that renders this region before retrying.",
            ),
            (
                RefusalRemedy::HostAlreadyUnparsable,
                "This file does not parse as it stands, before this region is written, so no run can write it until the existing TOML is repaired.",
            ),
            (
                RefusalRemedy::BetweenManagedRegions,
                "Reconcile the neighboring managed regions in the catalog before retrying; array hosts cannot depend on staged ownership migrations.",
            ),
            (
                RefusalRemedy::MalformedMarkers,
                "Without a matching pair of sentinels the boundary of the generated body cannot be established, so anvil will not write this region rather than risk appending a second copy of it. Restore the missing sentinel around the body anvil generated, or delete the stray one together with the body it was meant to enclose.",
            ),
            (
                RefusalRemedy::RetirementInference,
                "Identify the marker pair whose body matches the recorded generated content and remove only competing marker lines while preserving their bodies. If XML tokenization failed, repair the repository-owned XML first so anvil can inspect the complete host, then retry.",
            ),
            (
                RefusalRemedy::SyntaxChange,
                "Restore the catalog's previous comment syntax, or deliberately remove the old marker lines and their generated body before retrying with the new syntax.",
            ),
            (
                RefusalRemedy::XmlPlacement,
                "Create or restore a well-formed XML host with its closing document-root element on its own line so anvil can insert the managed region inside the root, then retry.",
            ),
            (
                RefusalRemedy::EditedRegion,
                "The body between the sentinels is anvil's to write, and it will not overwrite changes it did not make. Settings that must survive belong outside the sentinels, where anvil never touches them.",
            ),
        ] {
            assert_eq!(
                toml_array_plan_refusal(
                    "config.toml",
                    &crate::emit::managed_region::ManagedRegionRefusal::new(app_err!("problem"), remedy)
                )
                .to_string(),
                format!("Refused TOML array host config.toml: problem. No plan was produced; no files were changed. {expected}")
            );
        }
    }

    #[test]
    fn json_array_refusal_uses_json_parse_guidance_only_for_existing_host_errors() {
        let unparsable = crate::emit::managed_region::ManagedRegionRefusal::new(app_err!("problem"), RefusalRemedy::HostAlreadyUnparsable);
        assert_eq!(
            json_array_plan_refusal("config.json", &unparsable).to_string(),
            "Refused JSON array host config.json: problem. No plan was produced; no files were changed. \
             This file does not parse as it stands, before this region is written, so no run can write it until the existing JSON is repaired."
        );
        let planned = json_array_plan("{", &Manifest::default(), &json_array_catalog())
            .unwrap_err()
            .to_string();
        assert!(planned.contains("until the existing JSON is repaired"), "{planned}");
        assert!(!planned.contains("existing TOML"), "{planned}");
        let dependency = crate::emit::managed_region::ManagedRegionRefusal::new(app_err!("problem"), RefusalRemedy::BetweenManagedRegions);
        assert!(
            json_array_plan_refusal("config.json", &dependency)
                .to_string()
                .contains("Reconcile the neighboring managed regions")
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain the migration/refusal matrix; focused TOML validation, refusal and planning tests remain interpreted"
    )]
    fn toml_array_plan_refuses_header_dependencies_and_partial_migrations() {
        let header = "# >>> anvil-managed: parent\n[plugins]\n# <<< anvil-managed: parent\n";
        let entries = "default = [\n# >>> anvil-managed: entries\n\"required\",\n# <<< anvil-managed: entries\n\"user\"]\n";
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "parent", checksum_str("[plugins]\n"));
        manifest.set_region("config.toml", "entries", checksum_str("\"required\",\n"));
        let parent = RegionSpec {
            host: HostSelector::Path("config.toml".to_owned()),
            id: RegionId::new("parent"),
            body: "[other]\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let dependency = "Refused TOML array host config.toml: this change would remove or rebind the live TOML array selector [\"plugins\", \"default\"]. No plan was produced; no files were changed. Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported.";
        for array_first in [false, true] {
            let error = array_plan(
                &format!("{header}{entries}"),
                &manifest,
                &array_catalog(Some(parent.clone()), array_first),
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                if array_first {
                    dependency
                } else {
                    "Refused TOML array host config.toml: the managed region is outside its selected TOML array. No plan was produced; no files were changed. Keep array scaffolding repository-owned and independent of other regions. Ownership migrations are not supported."
                }
            );
        }
        // Both regions retiring must not rebind the remaining user array either.
        let empty = Catalog::builder(test_cli()).build().unwrap();
        assert_eq!(
            array_plan(&format!("{header}{entries}"), &manifest, &empty)
                .unwrap_err()
                .to_string(),
            dependency
        );
        let malformed = format!("{header}{entries}# >>> anvil-managed: stray\n");
        let error = array_plan(&malformed, &manifest, &empty).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Refused TOML array host config.toml: opening sentinel without its matching close. No plan was produced; no files were changed. Without a matching pair of sentinels the boundary of the generated body cannot be established, so anvil will not write this region rather than risk appending a second copy of it. Restore the missing sentinel around the body anvil generated, or delete the stray one together with the body it was meant to enclose."
        );
        let duplicate = format!("{header}{entries}\n[plugins]\nmode = true\n");
        for array_first in [false, true] {
            assert_eq!(
                array_plan(&duplicate, &manifest, &array_catalog(None, array_first))
                    .unwrap_err()
                    .to_string(),
                "Refused TOML array host config.toml: TOML parse error at line 10, column 2\n   |\n10 | [plugins]\n   |  ^^^^^^^\nduplicate key\n. No plan was produced; no files were changed. This file does not parse as it stands, before this region is written, so no run can write it until the existing TOML is repaired."
            );
        }
    }

    #[test]
    fn toml_array_plan_retirement_ignores_markers_in_multiline_string_data() {
        let source = "text = '''\n# >>> anvil-managed: entries\nnot ownership\n# <<< anvil-managed: entries\n'''\n[plugins]\ndefault = [\n# >>> anvil-managed: entries\n\"required\",\n# <<< anvil-managed: entries\n\"user\"]\n";
        let mut manifest = Manifest::default();
        manifest.set_region("config.toml", "entries", checksum_str("\"required\",\n"));
        let empty = Catalog::builder(test_cli()).build().unwrap();
        let plan = array_plan(source, &manifest, &empty).unwrap();
        assert_eq!(plan.items().len(), 1);
        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some(
                "text = '''\n# >>> anvil-managed: entries\nnot ownership\n# <<< anvil-managed: entries\n'''\n[plugins]\ndefault = [\n\"user\"]\n"
            )
        );
        assert_eq!(plan.projected_manifest(&manifest).regions.len(), 0);
    }

    #[test]
    fn toml_array_plan_rejects_resolved_identity_aliases_before_planning() {
        for (selector, workspace) in [
            (
                HostSelector::WorkspaceCargoToml,
                Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: true,
                },
            ),
            (
                HostSelector::SingleCrateCargoToml,
                Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                },
            ),
            (
                HostSelector::EachMemberManifest,
                Workspace {
                    members: vec![workspace::WorkspaceMember {
                        manifest_relpath: "Cargo.toml".to_owned(),
                    }],
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: true,
                },
            ),
        ] {
            let spec = RegionSpec {
                host: selector,
                id: RegionId::new("same"),
                body: "\"x\",\n".to_owned(),
                syntax: CommentSyntax::Hash,
            };
            let mut literal = spec.clone();
            literal.host = HostSelector::Path("Cargo.toml".to_owned());
            let catalog = Catalog::builder(test_cli())
                .with_artifact(Artifact::region(literal))
                .with_toml_array_region(TomlArrayRegionSpec {
                    region: spec,
                    path: vec!["items".to_owned()],
                })
                .build()
                .unwrap();
            let error = build_plan_with_hosts(
                Path::new("in-memory-array-tests"),
                &workspace,
                &Manifest::default(),
                &[],
                &catalog,
                &mut memory_hosts(),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "duplicate resolved region identity: Cargo.toml [same]");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain syntax-alias policy; focused identity, resolution and TOML planning tests remain interpreted"
    )]
    fn toml_array_plan_rejects_resolved_syntax_aliases_before_planning() {
        for selector in [
            HostSelector::WorkspaceCargoToml,
            HostSelector::SingleCrateCargoToml,
            HostSelector::EachMemberManifest,
        ] {
            let workspace = Workspace {
                members: vec![workspace::WorkspaceMember {
                    manifest_relpath: "Cargo.toml".to_owned(),
                }],
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: selector != HostSelector::SingleCrateCargoToml,
            };
            for reverse in [false, true] {
                for swap in [false, true] {
                    let literal = HostSelector::Path("Cargo.toml".to_owned());
                    let array = TomlArrayRegionSpec {
                        region: RegionSpec {
                            host: if swap { literal.clone() } else { selector.clone() },
                            id: RegionId::new("entries"),
                            body: "\"required\",\n".to_owned(),
                            syntax: CommentSyntax::Hash,
                        },
                        path: vec!["items".to_owned()],
                    };
                    let ordinary = Artifact::region(RegionSpec {
                        host: if swap { selector.clone() } else { literal },
                        id: RegionId::new("ordinary"),
                        body: String::new(),
                        syntax: CommentSyntax::SlashSlash,
                    });
                    let builder = Catalog::builder(test_cli());
                    let catalog = if reverse {
                        builder.with_artifact(ordinary).with_toml_array_region(array)
                    } else {
                        builder.with_toml_array_region(array).with_artifact(ordinary)
                    }
                    .build()
                    .unwrap();
                    let mut hosts = memory_hosts();
                    hosts.set("Cargo.toml", String::new());
                    let error = build_plan_with_hosts(
                        Path::new("in-memory-array-tests"),
                        &workspace,
                        &Manifest::default(),
                        &[],
                        &catalog,
                        &mut hosts,
                    )
                    .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        "region 'ordinary' has comment syntax incompatible with its TOML array host: Cargo.toml"
                    );
                }
            }
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain alias-resolution policy; focused identity, resolution and TOML planning tests remain interpreted"
    )]
    fn toml_array_plan_rejects_absent_owned_file_aliases() {
        for (array_host, owned_path) in [
            ("config.toml", "CONFIG.toml"),
            ("a/config.toml", "a//config.toml"),
            ("a//config.toml", "a/config.toml"),
        ] {
            for owned_first in [false, true] {
                let mut builder = Catalog::builder(test_cli());
                if owned_first {
                    builder = builder.with_artifact(Artifact::owned_file(owned_path, "other = true\n"));
                }
                let array = TomlArrayRegionSpec {
                    region: RegionSpec {
                        host: HostSelector::Path(array_host.to_owned()),
                        id: RegionId::new("entries"),
                        body: "\"x\",\n".to_owned(),
                        syntax: CommentSyntax::Hash,
                    },
                    path: vec!["items".to_owned()],
                };
                builder = builder.with_toml_array_region(array.clone());
                if !owned_first {
                    builder = builder.with_artifact(Artifact::owned_file(owned_path, "other = true\n"));
                }
                let workspace = Workspace {
                    members: Vec::new(),
                    manifest_relpath: "Cargo.toml".to_owned(),
                    has_workspace_table: false,
                };
                let mut hosts = memory_hosts();
                let root = Path::new("in-memory-array-tests");
                let resolved = (hosts.resolve)(root, array_host).unwrap();
                hosts.texts.insert(resolved, None);
                let error = build_plan_with_hosts(
                    Path::new("in-memory-array-tests"),
                    &workspace,
                    &Manifest::default(),
                    &[],
                    &builder.build().unwrap(),
                    &mut hosts,
                )
                .unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!("a TOML array host cannot also be an owned file: {owned_path}")
                );
                let catalog = Catalog::builder(test_cli()).with_toml_array_region(array).build().unwrap();
                let mut manifest = Manifest::default();
                manifest.files.insert(owned_path.to_owned(), checksum_str("other = true\n"));
                let error = build_plan_with_hosts(root, &workspace, &manifest, &[], &catalog, &mut hosts).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!("retire whole-file ownership separately before managing TOML array entries: {owned_path}")
                );
            }
        }
    }

    #[test]
    fn toml_array_plan_rejects_absent_case_aliases() {
        let mut builder = Catalog::builder(test_cli());
        for (host, id) in [("config.toml", "one"), ("CONFIG.toml", "two")] {
            builder = builder.with_toml_array_region(TomlArrayRegionSpec {
                region: RegionSpec {
                    host: HostSelector::Path(host.to_owned()),
                    id: RegionId::new(id),
                    body: "\"x\",\n".to_owned(),
                    syntax: CommentSyntax::Hash,
                },
                path: vec!["items".to_owned()],
            });
        }
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: false,
        };
        let mut hosts = memory_hosts();
        hosts.texts.insert("config.toml".to_owned(), None);
        hosts.texts.insert("CONFIG.toml".to_owned(), None);
        let error = build_plan_with_hosts(
            Path::new("in-memory-array-tests"),
            &workspace,
            &Manifest::default(),
            &[],
            &builder.build().unwrap(),
            &mut hosts,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "ambiguous casing for TOML array host: CONFIG.toml and config.toml"
        );
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    /// `plan_removals` resolves the host's casing before deciding what to
    /// remove, so this must too. A lock that records `Deny.toml` for a file now
    /// spelled `deny.toml` still owns that region, and the same pass is about
    /// to remove it — reading it as a region anvil does not own leaves it
    /// visible to the parser and refuses the replacement declaring the same
    /// table as a duplicate of something that is on its way out.
    #[test]
    fn a_case_only_host_rename_still_retires_a_clean_region() {
        let body = "[licenses]\nallow = [\"MIT\"]\n";
        let host_text = format!("# >>> anvil-managed: old\n{body}# <<< anvil-managed: old\n");
        let mut manifest = Manifest::default();
        manifest.set_region("Deny.toml", "old", checksum_str(body));

        let composed = ComposedHosts::default();
        let retiring = composed.retiring_regions(&manifest, "deny.toml", &host_text, CommentSyntax::Hash);

        assert_eq!(
            retiring,
            BTreeSet::from(["old".to_owned()]),
            "the recorded region is anvil's own however the host is spelled"
        );
    }

    /// The counterpart: a region the lock does not record under any spelling of
    /// the host is not anvil's to remove, so it stays and keeps the tables it
    /// declares.
    #[test]
    fn an_unrecorded_region_is_not_treated_as_retiring() {
        let host_text = "# >>> anvil-managed: old\n[licenses]\n# <<< anvil-managed: old\n";

        let retiring = ComposedHosts::default().retiring_regions(&Manifest::default(), "deny.toml", host_text, CommentSyntax::Hash);

        assert!(retiring.is_empty(), "a region anvil never wrote must not be masked away");
    }

    /// A composed host is only valid in one arrangement, so anvil classifies it
    /// before writing. A region whose markers cannot be read is its own
    /// diagnosis: folding it in with "absent" would report a broken region as a
    /// missing one and send the reader looking for content that is in fact
    /// right there, under a mismatched marker.
    #[test]
    fn a_malformed_sentinel_makes_a_composed_host_unsafe() {
        let text = "# syntax=docker/dockerfile:1\n# >>> anvil-managed: base\nFROM scratch\n";

        let state = composed_host_state(&["base", "layers"], "Dockerfile", text, &Manifest::default());

        let ComposedHostState::Unsafe(reason) = state else {
            panic!("a region that cannot be read must not be treated as absent");
        };
        assert!(
            reason.contains("its 'base' region cannot be read"),
            "the diagnosis must name the region carrying the broken marker: {reason}"
        );
    }

    /// The body of the delta config depends on what the host already declares,
    /// which means reading the host with its region removed. Markers that
    /// cannot be read make that impossible, and guessing "no repository key"
    /// from a file this could not parse would overwrite the repository's own
    /// settings.
    #[test]
    fn malformed_delta_markers_are_reported_rather_than_guessed() {
        let spec = RegionSpec {
            host: HostSelector::Path(".delta.toml".to_owned()),
            id: crate::catalog::artifact::RegionId::new(DELTA_REGION_ID),
            body: String::new(),
            syntax: CommentSyntax::Hash,
        };
        let host = format!("# >>> anvil-managed: {DELTA_REGION_ID}\n[delta]\nroot-files = []\n");

        let DeltaRegionBody::Malformed(reason) = delta_region_body(Some(&host), &spec) else {
            panic!("an unreadable host must not be silently treated as managed");
        };
        assert!(
            reason.contains("managed-region markers are malformed"),
            "the reason must say the markers are at fault, not the TOML: {reason}"
        );
    }

    /// The refusal diagnostic joins a reason to a fixed remedy, and the two
    /// classes of reason punctuate themselves differently: adoption writes
    /// whole sentences, while the parser backstop appends `toml_edit`'s error
    /// text, which does not end in a full stop. Supplying the break
    /// unconditionally produced `TOML rejects.. This region`, and omitting it
    /// unconditionally would run the parser's message straight into the remedy.
    mod refuse_region {
        use super::*;

        fn refusal_for(reason: &str) -> String {
            let mut plan = Plan::default();
            super::super::refuse_region(
                &mut plan,
                "deny.toml".to_owned(),
                "anvil-deny-advisories",
                reason,
                RefusalRemedy::HandWrittenTable,
            );
            plan.refusals().first().expect("a refusal is recorded").clone()
        }

        /// Each remedy answers a different question, and only one of the three
        /// mentions a hand-written table. A reader sent to reconcile a file
        /// they did not write has been told to look in the wrong place.
        #[test]
        fn each_fault_gets_its_own_remedy() {
            let reason = "splicing the region would leave deny.toml unparsable as TOML: duplicate key";
            let remedy_for = |remedy| {
                let mut plan = Plan::default();
                super::super::refuse_region(&mut plan, "deny.toml".to_owned(), "anvil-deny-advisories", reason, remedy);
                plan.refusals().first().expect("a refusal is recorded").clone()
            };

            let hand_written = remedy_for(RefusalRemedy::HandWrittenTable);
            assert!(hand_written.contains("Reconcile the hand-written table"), "{hand_written}");

            let generated = remedy_for(RefusalRemedy::InvalidGeneratedToml);
            assert!(generated.contains("Repair the catalog template"), "{generated}");

            let already = remedy_for(RefusalRemedy::HostAlreadyUnparsable);
            assert!(already.contains("does not parse as it stands"), "{already}");
            assert!(
                !already.contains("Reconcile the hand-written table"),
                "a pre-existing fault is not the reader's hand-written table: {already}"
            );

            let managed = remedy_for(RefusalRemedy::BetweenManagedRegions);
            assert!(managed.contains("re-run to complete it"), "{managed}");
            assert!(
                managed.contains("exchanging tables between two regions, which is not supported"),
                "a repeat has to be distinguishable from a move in progress: {managed}"
            );
            assert!(
                !managed.contains("Reconcile the hand-written table"),
                "nothing hand-written is involved: {managed}"
            );

            let retirement = remedy_for(RefusalRemedy::EditedRetirement);
            assert!(
                retirement.contains("no longer declares this region"),
                "the reader is told why anvil stopped instead of removing it: {retirement}"
            );
            assert!(
                !retirement.contains("Reconcile the hand-written table"),
                "nothing was parsed and no table collided: {retirement}"
            );

            let edited = remedy_for(RefusalRemedy::EditedRegion);
            assert!(
                edited.contains("outside the sentinels"),
                "an edited live region is told where its settings belong: {edited}"
            );
            assert!(
                !edited.contains("Reconcile the hand-written table"),
                "an edited body is not a table collision: {edited}"
            );

            let markers = remedy_for(RefusalRemedy::MalformedMarkers);
            assert!(
                markers.contains("second copy"),
                "the reader is told what anvil refused to risk: {markers}"
            );
            assert!(
                !markers.contains("Reconcile the hand-written table"),
                "a marker fault has nothing to do with a table: {markers}"
            );

            let syntax = remedy_for(RefusalRemedy::SyntaxChange);
            assert!(syntax.contains("previous comment syntax"), "{syntax}");
            assert!(!syntax.contains("missing sentinel"), "{syntax}");

            let xml = remedy_for(RefusalRemedy::XmlPlacement);
            assert!(xml.contains("inside the root"), "{xml}");
        }

        #[test]
        fn a_reason_that_ends_a_sentence_is_not_given_a_second_full_stop() {
            let refusal = refusal_for("keeping both would repeat the key, which TOML rejects.");

            assert!(
                refusal.contains("which TOML rejects. This region was left unchanged"),
                "one full stop, one space: {refusal}"
            );
            assert!(!refusal.contains(".."), "no doubled full stop: {refusal}");
        }

        #[test]
        fn a_reason_without_a_full_stop_is_given_one() {
            let refusal = refusal_for("splicing the region would leave deny.toml unparsable as TOML: expected `]`");

            assert!(
                refusal.contains("expected `]`. This region was left unchanged"),
                "the reason is closed before the remedy begins: {refusal}"
            );
        }

        /// Trailing whitespace on the reason must not defeat the check: the
        /// break is decided by the last non-space character, and the reason is
        /// still emitted exactly as it arrived.
        #[test]
        fn a_trailing_space_does_not_hide_the_full_stop() {
            let refusal = refusal_for("which TOML rejects. ");

            assert!(!refusal.contains(".."), "no doubled full stop: {refusal}");
            assert!(
                refusal.contains("which TOML rejects.  This region was left unchanged"),
                "the reason's own trailing space is preserved: {refusal}"
            );
        }

        /// The plan still accounts for the region it refused, as a no-op —
        /// otherwise the summary would simply not mention it.
        #[test]
        fn the_refused_region_is_still_planned_as_a_no_op() {
            let mut plan = Plan::default();
            super::super::refuse_region(
                &mut plan,
                "deny.toml".to_owned(),
                "anvil-deny-advisories",
                "because.",
                RefusalRemedy::HandWrittenTable,
            );

            let item = plan.items().first().expect("the region is planned");
            assert_eq!(item.decision, Decision::LeaveAlone);
            assert_eq!(
                item.target,
                Target::Region {
                    host: "deny.toml".to_owned(),
                    id: "anvil-deny-advisories".to_owned(),
                }
            );
        }
    }

    /// `composed_placement` decides where an *absent* region lands in a host
    /// whose order is semantic. Every branch matters: getting it wrong puts a
    /// newly added region after ones it must precede, which for a Dockerfile
    /// means `FROM` below the layers that depend on it.
    mod composed_placement {
        use super::*;

        const SCAFFOLD: &str = "# syntax=docker/dockerfile:1\n";
        const ORDER: &[&str] = &["a", "b", "c"];

        fn region(id: &str, body: &str) -> String {
            format!("# >>> anvil-managed: {id}\n{body}# <<< anvil-managed: {id}\n")
        }

        #[test]
        fn a_host_that_does_not_exist_yet_appends() {
            // Nothing to order against; the regions are written in catalog
            // order onto the scaffold.
            assert_eq!(super::super::composed_placement(ORDER, SCAFFOLD, "b", None), RegionPlacement::End);
        }

        #[test]
        fn a_region_already_present_is_replaced_where_it_is() {
            let host = format!("{SCAFFOLD}{}", region("b", "body\n"));
            assert_eq!(
                super::super::composed_placement(ORDER, SCAFFOLD, "b", Some(&host)),
                RegionPlacement::End,
                "an existing region is upserted in place, so the offset is never consulted"
            );
        }

        #[test]
        fn a_region_outside_the_declared_order_appends() {
            let host = format!("{SCAFFOLD}{}", region("a", "body\n"));
            assert_eq!(
                super::super::composed_placement(ORDER, SCAFFOLD, "unknown", Some(&host)),
                RegionPlacement::End
            );
        }

        #[test]
        fn a_missing_region_lands_after_its_nearest_present_predecessor() {
            // `c` is absent and both `a` and `b` are present, so it must follow
            // `b` -- the nearest, not merely the first.
            let host = format!("{SCAFFOLD}{}{}", region("a", "first\n"), region("b", "second\n"));
            let RegionPlacement::At(offset) = super::super::composed_placement(ORDER, SCAFFOLD, "c", Some(&host)) else {
                panic!("a missing region with a present predecessor must be placed by offset");
            };
            assert_eq!(offset, host.len(), "it belongs after the close of `b`");
        }

        #[test]
        fn a_missing_region_skips_predecessors_that_are_absent_too() {
            // `c` is missing and so is its nearest predecessor `b`, so the
            // search has to walk past `b` and anchor on `a`. A fixture where
            // the first candidate matches would never exercise the skip.
            let host = format!("{SCAFFOLD}{}", region("a", "first\n"));
            let RegionPlacement::At(offset) = super::super::composed_placement(ORDER, SCAFFOLD, "c", Some(&host)) else {
                panic!("expected an offset placement");
            };
            assert_eq!(offset, host.len(), "it belongs after the close of `a`, the only one present");
        }

        #[test]
        fn the_first_region_lands_below_the_scaffold_never_above_it() {
            // The scaffold is the parser directive, which BuildKit honors only
            // as line 1. Placing the first region at byte 0 would push it down.
            let host = format!("{SCAFFOLD}{}", region("b", "second\n"));
            let RegionPlacement::At(offset) = super::super::composed_placement(ORDER, SCAFFOLD, "a", Some(&host)) else {
                panic!("expected an offset placement");
            };
            assert_eq!(offset, SCAFFOLD.trim_end_matches('\n').len());
            assert!(offset > 0, "the directive must keep line 1");
        }

        #[test]
        fn scaffold_first_line_matching_does_not_accept_partial_parser_keys() {
            for (scaffold, host, offset) in [
                ("# syntax=docker/dockerfile:1\n", "# syntactic=different\nFROM base\n", 0),
                (
                    "# ordinary header\nlater\n",
                    "# ordinary header\nFROM base\n",
                    "# ordinary header".len(),
                ),
                ("", "\nFROM base\n", 0),
                ("", "FROM base\n", 0),
            ] {
                assert_eq!(
                    super::super::composed_placement(&["new"], scaffold, "new", Some(host)),
                    RegionPlacement::At(offset),
                    "{scaffold:?}, {host:?}"
                );
            }
        }

        #[test]
        fn a_scaffold_that_grew_still_places_below_its_first_line() {
            // A scaffold is written once and never reconciled, so a file created
            // by an earlier release carries only what that release seeded. If a
            // later scaffold gains a line, a whole-prefix comparison stops
            // matching every such file at once and drops the region to byte 0,
            // above the directive. Only the first line is load-bearing.
            const GROWN: &str = "# syntax=docker/dockerfile:1\n# added later\n";
            let host = format!("{SCAFFOLD}{}", region("b", "second\n"));
            let RegionPlacement::At(offset) = super::super::composed_placement(ORDER, GROWN, "a", Some(&host)) else {
                panic!("expected an offset placement");
            };
            assert!(offset > 0, "the directive must keep line 1");
            assert_eq!(offset, "# syntax=docker/dockerfile:1".len());
        }

        #[test]
        fn an_upgraded_parser_directive_keeps_line_one() {
            // `# syntax=docker/dockerfile:1.7` is an equally valid directive and
            // a repository may well have upgraded to it. Equality with the
            // scaffold fails, so the region must still land after the whole
            // line the file carries: at byte 0 it would sit above the directive
            // and BuildKit would ignore the frontend pin, and at the scaffold's
            // own length it would cut the directive in half.
            const UPGRADED: &str = "# syntax=docker/dockerfile:1.7";
            let host = format!("{UPGRADED}\n{}", region("b", "second\n"));
            assert_eq!(
                super::super::composed_placement(ORDER, SCAFFOLD, "a", Some(&host)),
                RegionPlacement::At(UPGRADED.len()),
                "the region belongs after the directive the file actually carries"
            );
        }

        #[test]
        fn a_directive_only_host_uses_its_full_length() {
            const DIRECTIVE: &str = "# syntax=docker/dockerfile:1.7";
            assert_eq!(
                super::super::composed_placement(ORDER, SCAFFOLD, "a", Some(DIRECTIVE)),
                RegionPlacement::At(DIRECTIVE.len())
            );
        }

        #[test]
        fn a_first_line_that_is_not_a_parser_directive_places_at_the_top() {
            // Only a directive earns the reserved first line. Anything else is
            // ordinary content the region goes above.
            let host = format!("FROM scratch\n{}", region("b", "second\n"));
            assert_eq!(
                super::super::composed_placement(ORDER, SCAFFOLD, "a", Some(&host)),
                RegionPlacement::At(0)
            );
        }
        #[test]
        fn a_host_without_the_scaffold_places_the_first_region_at_the_top() {
            let host = region("b", "second\n");
            assert_eq!(
                super::super::composed_placement(ORDER, SCAFFOLD, "a", Some(&host)),
                RegionPlacement::At(0)
            );
        }

        #[test]
        fn a_crlf_host_still_keeps_the_scaffold_on_line_one() {
            // `text` is read verbatim, while the scaffold is an LF `include_str!`,
            // so a CRLF working tree must not look like a host that never carried
            // the scaffold -- which would place the first region at byte 0, above
            // the parser directive `BuildKit` honors nowhere else.
            let host = format!("{SCAFFOLD}{}", region("b", "second\n")).replace('\n', "\r\n");
            let RegionPlacement::At(offset) = super::super::composed_placement(ORDER, SCAFFOLD, "a", Some(&host)) else {
                panic!("expected an offset placement");
            };
            assert_eq!(
                offset,
                SCAFFOLD.trim_end_matches('\n').len(),
                "the CR is a line ending, not part of the parser directive"
            );
            assert_eq!(&host[..offset], SCAFFOLD.trim_end_matches('\n'));
        }

        #[test]
        fn the_test_scaffold_is_the_one_production_uses() {
            // Every case above is argued against a real Dockerfile. A stub that
            // drifted from the emitted scaffold would let them all pass while
            // production placed a region above the directive.
            assert_eq!(
                SCAFFOLD,
                crate::anvil::artifacts::container::composed_host().scaffold,
                "the placement tests must exercise the scaffold anvil actually seeds"
            );
        }
    }

    fn empty_workspace() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        );
        write(
            &root.join("crates/alpha/Cargo.toml"),
            "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write(&root.join("crates/alpha/src/lib.rs"), "");
        tmp
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_fork_region_absent_from_the_composed_order_is_refused() {
        // A downstream catalog can add a region to a composed host at run time,
        // where the registry test in `artifacts::mod` cannot see it. Placement
        // defaults to end-of-file, which for this host is below the region that
        // closes the file, and the host would still classify as composable on
        // every later run -- so planning stops instead of appending below `CMD`.
        let tmp = empty_workspace();
        let catalog = Catalog::anvil()
            .into_builder()
            .with_artifact(Artifact::region(crate::catalog::RegionSpec {
                host: crate::catalog::HostSelector::Path(".anvil/container/Dockerfile".to_owned()),
                id: crate::catalog::RegionId::new("fork-invented"),
                body: "RUN echo fork\n".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();

        let err = run_update(&catalog, &local_only(), tmp.path()).unwrap_err();

        let message = format!("{err}");
        assert!(
            message.contains("fork-invented") && message.contains("order"),
            "the refusal must name the region and the contract it breaks, got: {message}"
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn existing_lowercase_justfile_is_reused_not_duplicated() {
        // Proposal: anvil follows whatever casing the repo already uses. A
        // pre-existing lowercase `justfile` must be spliced into, not shadowed
        // by a new capital `Justfile`.
        let tmp = empty_workspace();
        std::fs::write(tmp.path().join("justfile"), "# user recipes\n").unwrap();
        let args = local_only();

        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(outcome.applied);

        let lower = std::fs::read_to_string(tmp.path().join("justfile")).unwrap();
        assert!(lower.contains("# user recipes"), "user content preserved");
        assert!(
            lower.contains("anvil-managed: anvil-imports"),
            "region spliced into the lowercase file"
        );

        // The manifest tracks the on-disk (lowercase) host, so a second run is
        // a no-op rather than re-proposing or orphaning the region.
        let second = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(!second.plan.has_changes(), "second run should be idempotent");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn first_run_writes_everything_local_only() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(outcome.applied);
        assert_eq!(outcome.backends.len(), 0);
        assert!(outcome.plan.has_changes());

        for expected in [
            "Justfile",
            ".anvil/anvil.just",
            ".anvil/checks.just",
            ".anvil/groups.just",
            ".anvil/helpers.just",
            ".anvil/setup.just",
            ".anvil/container.just",
            ".anvil/manifest.toml",
            ".anvil/container/Dockerfile",
            ".anvil/container/Dockerfile.dockerignore",
            "deny.toml",
            "rustfmt.toml",
            ".delta.toml",
            "clippy.toml",
        ] {
            assert!(tmp.path().join(expected).is_file(), "expected '{expected}' after update");
        }

        let root_manifest = fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
        for region in [
            "anvil-workspace-rust-lints",
            "anvil-workspace-rustdoc-lints",
            "anvil-workspace-clippy-lints",
            "anvil-workspace-spellotron",
        ] {
            assert!(root_manifest.contains(&format!("# >>> anvil-managed: {region}")));
        }
        let member_manifest = fs::read_to_string(tmp.path().join("crates/alpha/Cargo.toml")).unwrap();
        assert!(member_manifest.contains("# >>> anvil-managed: anvil-lints"));
        assert!(member_manifest.contains("workspace = true"));
        let justfile = fs::read_to_string(tmp.path().join("Justfile")).unwrap();
        assert!(justfile.contains("set windows-shell"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn second_run_is_idempotent_and_in_sync() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let second = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(!second.plan.has_changes(), "second run should be a no-op");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn dry_run_does_not_write() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: true,
            force: false,
        };
        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(!outcome.applied);
        assert!(outcome.plan.has_changes());
        assert!(!tmp.path().join(".anvil/anvil.just").exists());
        assert!(!Manifest::path_for(tmp.path()).exists());
    }

    fn assert_dry_run_detects_manifest_drift(mutate: impl FnOnce(&mut Manifest)) {
        let tmp = empty_workspace();
        let catalog = Catalog::anvil();
        let _ = run_update(&catalog, &local_only(), tmp.path()).unwrap();

        let mut manifest = Manifest::load(tmp.path()).unwrap();
        mutate(&mut manifest);
        manifest.save(tmp.path()).unwrap();
        let stale_lock = fs::read_to_string(Manifest::path_for(tmp.path())).unwrap();

        let mut args = local_only();
        args.dry_run = true;
        let outcome = run_update(&catalog, &args, tmp.path()).unwrap();

        assert!(!outcome.applied);
        assert_eq!(outcome.plan.dry_run_exit_code(), 1);
        assert!(outcome.plan.summary(Some(&manifest)).contains(".anvil/manifest.toml"));
        assert_eq!(fs::read_to_string(Manifest::path_for(tmp.path())).unwrap(), stale_lock);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn dry_run_detects_stale_manifest_checksum() {
        assert_dry_run_detects_manifest_drift(|manifest| {
            let path = manifest.files.keys().next().unwrap().clone();
            manifest.files.insert(path, "sha256:stale".to_owned());
        });
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn dry_run_detects_missing_manifest_region() {
        assert_dry_run_detects_manifest_drift(|manifest| {
            let key = manifest.regions.keys().next().unwrap().clone();
            manifest.regions.remove(&key);
        });
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn dry_run_detects_stale_catalog_checksum() {
        assert_dry_run_detects_manifest_drift(|manifest| {
            manifest.catalog_checksum = Some("sha256:stale".to_owned());
        });
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn dry_run_detects_noncanonical_manifest_text() {
        let tmp = empty_workspace();
        let catalog = Catalog::anvil();
        let _ = run_update(&catalog, &local_only(), tmp.path()).unwrap();
        let lock_path = Manifest::path_for(tmp.path());
        let canonical = fs::read_to_string(&lock_path).unwrap();
        fs::write(&lock_path, format!("{canonical}\n")).unwrap();

        let mut args = local_only();
        args.dry_run = true;
        let outcome = run_update(&catalog, &args, tmp.path()).unwrap();

        assert_eq!(outcome.plan.dry_run_exit_code(), 1);
        assert_eq!(fs::read_to_string(lock_path).unwrap(), format!("{canonical}\n"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn dry_run_accepts_crlf_manifest_text() {
        let tmp = empty_workspace();
        let catalog = Catalog::anvil();
        let _ = run_update(&catalog, &local_only(), tmp.path()).unwrap();
        let lock_path = Manifest::path_for(tmp.path());
        let crlf = fs::read_to_string(&lock_path).unwrap().replace('\n', "\r\n");
        fs::write(&lock_path, &crlf).unwrap();

        let mut args = local_only();
        args.dry_run = true;
        let outcome = run_update(&catalog, &args, tmp.path()).unwrap();

        assert_eq!(outcome.plan.dry_run_exit_code(), 0);
        assert_eq!(fs::read_to_string(lock_path).unwrap(), crlf);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn run_stamps_tool_and_catalog_checksum_into_lock() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let catalog = Catalog::anvil();
        let _ = run_update(&catalog, &args, tmp.path()).unwrap();

        let saved = Manifest::load(tmp.path()).unwrap();
        assert_eq!(saved.tool.as_deref(), Some("anvil"));
        assert_eq!(saved.tool_version, Some(catalog.cli().version.clone()));
        assert_eq!(saved.catalog_checksum, Some(catalog.checksum()));
    }

    /// Redundant markers around a complete pair are still cleaned up, and the
    /// result settles. Markers that do NOT pair up are a different case
    /// entirely -- see `unpaired_markers_are_refused_rather_than_unmanaged`.
    #[cfg_attr(miri, ignore = "uses filesystem")]
    #[test]
    fn marker_recovery_preserves_content_and_settles_for_all_syntaxes() {
        for (syntax, prefix, open, close, suffix) in [
            (
                CommentSyntax::Hash,
                "",
                "# >>> anvil-managed: repair\r\n",
                "# <<< anvil-managed: repair\r\n",
                "",
            ),
            (
                CommentSyntax::SlashSlash,
                "",
                "// >>> anvil-managed: repair\r\n",
                "// <<< anvil-managed: repair\r\n",
                "",
            ),
            (
                CommentSyntax::Xml,
                "<root>\r\n",
                "<!-- >>> anvil-managed: repair -->\r\n",
                "<!-- <<< anvil-managed: repair -->\r\n",
                "</root>\r\n",
            ),
        ] {
            let catalog = Catalog::builder(CliMeta::new("anvil"))
                .with_artifact(Artifact::region(RegionSpec {
                    host: HostSelector::Path("host.txt".to_owned()),
                    id: RegionId::new("repair"),
                    body: "generated\n".to_owned(),
                    syntax,
                }))
                .build()
                .unwrap();
            for input in [
                format!("{prefix}{open}{open}generated\r\n{close}user\r\n{suffix}"),
                format!("{prefix}{open}generated\r\n{close}user\r\n{close}{suffix}"),
            ] {
                let tmp = empty_workspace();
                let path = tmp.path().join("host.txt");
                write(&path, &input);
                let outcome = run_update(&catalog, &local_only(), tmp.path()).unwrap();
                assert_eq!(outcome.plan.refusals().len(), 0);
                let output = fs::read_to_string(&path).unwrap();
                let region = find_region(&output, "repair", syntax).unwrap().unwrap();
                assert_eq!(region.body_str(), "generated\r\n");
                assert!(remove_region(&output, "repair", syntax).unwrap().contains("user"));
                assert_eq!(output.matches(open).count(), 1);
                assert_eq!(output.matches(close).count(), 1);
                assert!(!output.replace("\r\n", "").contains('\n'));
                assert!(!run_update(&catalog, &local_only(), tmp.path()).unwrap().plan.has_changes());
                assert_eq!(fs::read_to_string(&path).unwrap(), output);
            }
        }
    }

    #[test]
    fn absent_xml_region_is_inserted_inside_the_project_root() {
        let spec = RegionSpec {
            host: HostSelector::Path("dirs.proj".to_owned()),
            id: RegionId::new("projects"),
            body: "  <Project Include=\"generated.proj\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let (plan, _) = managed_region_plan(
            Some("<Project>\n  <Import Project=\"repository.props\" />\n</Project>\n"),
            &Manifest::default(),
            &spec,
        );

        assert_eq!(plan.refusals().len(), 0);
        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some(concat!(
                "<Project>\n",
                "  <Import Project=\"repository.props\" />\n",
                "\n",
                "<!-- >>> anvil-managed: projects -->\n",
                "  <Project Include=\"generated.proj\" />\n",
                "<!-- <<< anvil-managed: projects -->\n",
                "\n",
                "</Project>\n",
            ))
        );
    }

    #[test]
    fn absent_xml_region_is_inserted_inside_an_arbitrary_document_root() {
        let spec = RegionSpec {
            host: HostSelector::Path("config.xml".to_owned()),
            id: RegionId::new("settings"),
            body: "  <setting name=\"generated\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let (plan, _) = managed_region_plan(
            Some("<configuration>\n  <setting name=\"user\" />\n</configuration>\n"),
            &Manifest::default(),
            &spec,
        );

        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some(concat!(
                "<configuration>\n",
                "  <setting name=\"user\" />\n",
                "\n",
                "<!-- >>> anvil-managed: settings -->\n",
                "  <setting name=\"generated\" />\n",
                "<!-- <<< anvil-managed: settings -->\n",
                "\n",
                "</configuration>\n",
            ))
        );
    }

    #[test]
    fn changing_a_live_region_syntax_refuses_without_duplicating_the_region() {
        let spec = RegionSpec {
            host: HostSelector::Path("host.txt".to_owned()),
            id: RegionId::new("projects"),
            body: "generated\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let complete = "# >>> anvil-managed: projects\ngenerated\n# <<< anvil-managed: projects\n";
        let malformed = "# >>> anvil-managed: projects\ngenerated\n";
        for host in [complete, malformed] {
            let mut manifest = Manifest::default();
            manifest.set_region("host.txt", "projects", checksum_str("generated\n"));
            let (plan, hosts) = managed_region_plan(Some(host), &manifest, &spec);

            assert_eq!(
                plan.refusals(),
                &["Refused to manage host.txt [projects]: existing marker lines use hash comments, but the catalog now declares XML comments. \
                   Changing marker syntax in place is not supported because the manifest does not record the previous syntax. This region was left unchanged; \
                   other regions in the same file and other artifacts may still be updated. Restore the catalog's previous comment syntax, or deliberately \
                   remove the old marker lines and their generated body before retrying with the new syntax."
                    .to_owned()]
            );
            assert_eq!(hosts.cached("host.txt").as_deref(), Some(host));
            assert_eq!(host.matches("generated").count(), 1);
        }
    }

    #[test]
    fn untracked_region_in_another_syntax_is_refused_without_duplication() {
        let host = "# >>> anvil-managed: projects\ngenerated\n# <<< anvil-managed: projects\n";
        let spec = RegionSpec {
            host: HostSelector::Path("host.txt".to_owned()),
            id: RegionId::new("projects"),
            body: "generated\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };

        let (plan, hosts) = managed_region_plan(Some(host), &Manifest::default(), &spec);

        assert_eq!(
            plan.refusals(),
            &["Refused to manage host.txt [projects]: existing marker lines use hash comments, but the catalog now declares slash-slash comments. \
               Changing marker syntax in place is not supported because the manifest does not record the previous syntax. This region was left unchanged; \
               other regions in the same file and other artifacts may still be updated. Restore the catalog's previous comment syntax, or deliberately \
               remove the old marker lines and their generated body before retrying with the new syntax."
                .to_owned()]
        );
        assert_eq!(hosts.cached("host.txt").as_deref(), Some(host));
        assert_eq!(host.matches("generated").count(), 1);
    }

    #[test]
    fn empty_declared_syntax_pair_does_not_mask_the_tracked_region() {
        let host = "# >>> anvil-managed: projects\ngenerated\n# <<< anvil-managed: projects\n\
                    // >>> anvil-managed: projects\n// <<< anvil-managed: projects\n";
        let spec = RegionSpec {
            host: HostSelector::Path("host.txt".to_owned()),
            id: RegionId::new("projects"),
            body: "generated\n".to_owned(),
            syntax: CommentSyntax::SlashSlash,
        };
        let mut manifest = Manifest::default();
        manifest.set_region("host.txt", "projects", checksum_str("generated\n"));
        let (plan, hosts) = managed_region_plan(Some(host), &manifest, &spec);

        assert_eq!(
            plan.refusals(),
            &["Refused to manage host.txt [projects]: existing marker lines use hash comments, but the catalog now declares slash-slash comments. \
               Changing marker syntax in place is not supported because the manifest does not record the previous syntax. This region was left unchanged; \
               other regions in the same file and other artifacts may still be updated. Restore the catalog's previous comment syntax, or deliberately \
               remove the old marker lines and their generated body before retrying with the new syntax."
                .to_owned()]
        );
        assert_eq!(hosts.cached("host.txt").as_deref(), Some(host));
    }

    #[test]
    fn live_syntax_change_refuses_when_xml_failure_hides_the_tracked_pair() {
        let host = "<root>\n<broken attr=>\n<!-- >>> anvil-managed: settings -->\n  <generated />\n<!-- <<< anvil-managed: settings -->\n</root>\n";
        let spec = RegionSpec {
            host: HostSelector::Path("config.xml".to_owned()),
            id: RegionId::new("settings"),
            body: "setting = true\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let mut manifest = Manifest::default();
        manifest.set_region("config.xml", "settings", checksum_str("  <generated />\n"));
        let (plan, hosts) = managed_region_plan(Some(host), &manifest, &spec);

        assert_eq!(
            plan.refusals(),
            &["Refused to manage config.xml [settings]: managed region 'settings' in 'config.xml' has XML marker-shaped lines after an XML tokenization failure, so \
               absence cannot be proven. This region was left unchanged; other regions in the same file and other artifacts may still be updated. Restore the catalog's \
               previous comment syntax, or deliberately remove the old marker lines and their generated body before retrying with the new syntax."
                .to_owned()]
        );
        assert_eq!(hosts.cached("config.xml").as_deref(), Some(host));
    }

    #[test]
    fn deleted_live_region_markers_allow_regeneration_in_the_declared_syntax() {
        for (host, syntax, path) in [
            ("<root>\n</root>\n", CommentSyntax::Xml, "config.xml"),
            ("user content\n", CommentSyntax::SlashSlash, "config.txt"),
        ] {
            let spec = RegionSpec {
                host: HostSelector::Path(path.to_owned()),
                id: RegionId::new("settings"),
                body: "generated\n".to_owned(),
                syntax,
            };
            let mut manifest = Manifest::default();
            manifest.set_region(path, "settings", checksum_str("old generated\n"));
            let (plan, _) = managed_region_plan(Some(host), &manifest, &spec);

            assert!(plan.refusals().is_empty(), "{:?}", plan.refusals());
            assert_eq!(plan.items()[0].decision, Decision::Write);
            assert!(plan.items()[0].spliced_host.as_deref().unwrap().contains("anvil-managed: settings"));
        }
    }

    #[test]
    fn existing_xml_region_outside_the_document_root_is_refused() {
        let spec = RegionSpec {
            host: HostSelector::Path("config.xml".to_owned()),
            id: RegionId::new("settings"),
            body: "  <setting name=\"generated\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let mut manifest = Manifest::default();
        manifest.set_region("config.xml", "settings", checksum_str(""));
        for host in [
            "<!-- >>> anvil-managed: settings -->\n<!-- <<< anvil-managed: settings -->\n<configuration>\n</configuration>\n",
            "<configuration>\n</configuration>\n<!-- >>> anvil-managed: settings -->\n<!-- <<< anvil-managed: settings -->\n",
        ] {
            let (plan, hosts) = managed_region_plan(Some(host), &manifest, &spec);

            assert_eq!(
                plan.refusals(),
                &["Refused to manage config.xml [settings]: the existing XML managed region is outside the document root. This region was left unchanged; other regions \
                   in the same file and other artifacts may still be updated. Create or restore a well-formed XML host with its closing document-root element on its own \
                   line so anvil can insert the managed region inside the root, then retry."
                    .to_owned()]
            );
            assert_eq!(hosts.cached("config.xml").as_deref(), Some(host));
        }
    }

    #[test]
    fn existing_xml_region_may_touch_the_document_root_boundaries() {
        let host = "<configuration>\n<!-- >>> anvil-managed: settings -->\n\
                    <!-- <<< anvil-managed: settings -->\n</configuration>\n";
        let spec = RegionSpec {
            host: HostSelector::Path("config.xml".to_owned()),
            id: RegionId::new("settings"),
            body: String::new(),
            syntax: CommentSyntax::Xml,
        };
        let mut manifest = Manifest::default();
        manifest.set_region("config.xml", "settings", checksum_str(""));
        let (plan, _) = managed_region_plan(Some(host), &manifest, &spec);

        assert_eq!(plan.refusals().len(), 0);
        assert_eq!(plan.items()[0].decision, Decision::InSync);
    }

    #[test]
    fn xml_region_containment_includes_exact_root_boundaries() {
        let root = crate::region::XmlRootBounds {
            opening_end: 10,
            closing_start: 20,
            closing_line_start: Some(20),
        };
        assert!(region_is_inside_xml_root(10, 20, root));
        assert!(region_is_inside_xml_root(11, 19, root));
        assert!(!region_is_inside_xml_root(9, 20, root));
        assert!(!region_is_inside_xml_root(10, 21, root));
    }

    #[test]
    fn compact_xml_root_refuses_region_introduction() {
        let spec = RegionSpec {
            host: HostSelector::Path("dirs.proj".to_owned()),
            id: RegionId::new("projects"),
            body: "  <Project Include=\"generated.proj\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let host = "<Project></Project>\n";
        let (plan, hosts) = managed_region_plan(Some(host), &Manifest::default(), &spec);

        assert_eq!(
            plan.refusals(),
            &["Refused to manage dirs.proj [projects]: the XML host has no complete-line closing root element, so a safe insertion point cannot be established. \
               This region was left unchanged; other regions in the same file and other artifacts may still be updated. Create or restore a well-formed XML host \
               with its closing document-root element on its own line so anvil can insert the managed region inside the root, then retry."
                .to_owned()]
        );
        assert_eq!(hosts.cached("dirs.proj").as_deref(), Some(host));
    }

    #[test]
    fn missing_xml_host_refuses_region_introduction() {
        let spec = RegionSpec {
            host: HostSelector::Path("dirs.proj".to_owned()),
            id: RegionId::new("projects"),
            body: "  <Project Include=\"generated.proj\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let (plan, hosts) = managed_region_plan(None, &Manifest::default(), &spec);

        assert_eq!(
            plan.refusals(),
            &["Refused to manage dirs.proj [projects]: the XML host does not exist, so its document root and a safe insertion point cannot be established. This region \
               was left unchanged; other regions in the same file and other artifacts may still be updated. Create or restore a well-formed XML host with its closing \
               document-root element on its own line so anvil can insert the managed region inside the root, then retry."
                .to_owned()]
        );
        assert_eq!(hosts.cached("dirs.proj"), None);
    }

    #[test]
    fn xml_insertion_ignores_project_close_text_inside_trailing_comment() {
        let spec = RegionSpec {
            host: HostSelector::Path("dirs.proj".to_owned()),
            id: RegionId::new("projects"),
            body: "  <Project Include=\"generated.proj\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let host = "<Project>\n</Project>\n<!--\n</Project>\n-->\n";
        let (plan, _) = managed_region_plan(Some(host), &Manifest::default(), &spec);

        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some(
                "<Project>\n\n<!-- >>> anvil-managed: projects -->\n  <Project Include=\"generated.proj\" />\n<!-- <<< anvil-managed: projects -->\n\n</Project>\n<!--\n</Project>\n-->\n"
            )
        );
    }

    #[test]
    fn xml_region_ids_that_match_toml_special_cases_still_insert_inside_root() {
        for id in ["anvil-rust-lints", "anvil-delta"] {
            assert_eq!(
                region_placement(id, CommentSyntax::Xml, Some("<Project>\n</Project>\n")),
                Ok(RegionPlacement::At("<Project>\n".len()))
            );
        }
        let spec = RegionSpec {
            host: HostSelector::Path("dirs.proj".to_owned()),
            id: RegionId::new("anvil-rust-lints"),
            body: "  <Project Include=\"generated.proj\" />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let (plan, _) = managed_region_plan(Some("<Project>\n</Project>\n"), &Manifest::default(), &spec);
        let spliced = plan.items()[0].spliced_host.as_deref().unwrap();
        assert!(spliced.find("anvil-managed").unwrap() < spliced.find("</Project>").unwrap());

        let delta_spec = RegionSpec {
            host: HostSelector::Path("config.xml".to_owned()),
            id: RegionId::new(DELTA_REGION_ID),
            body: "  <generated />\n".to_owned(),
            syntax: CommentSyntax::Xml,
        };
        let (plan, _) = managed_region_plan(Some("<root>\n</root>\n"), &Manifest::default(), &delta_spec);
        assert!(plan.refusals().is_empty(), "{:?}", plan.refusals());
        assert!(plan.items()[0].spliced_host.as_deref().unwrap().contains("<generated />"));
    }

    /// A region that has lost one of its sentinels still holds a body anvil
    /// generated, and nothing can prove where that body ends. Discarding the
    /// surviving marker -- which this used to do -- hands the body back to the
    /// repository, and
    /// the writer then appends the template beside it, leaving two copies of
    /// the same content with only the newer one tracked. The file is left
    /// exactly as found instead, and the region is refused until a human
    /// restores the boundary.
    #[cfg_attr(miri, ignore = "uses filesystem")]
    #[test]
    fn unpaired_markers_are_refused_rather_than_unmanaged() {
        use crate::catalog::{CliMeta, RegionId};
        for (syntax, open, close) in [
            (
                CommentSyntax::Hash,
                "# >>> anvil-managed: repair\r\n",
                "# <<< anvil-managed: repair\r\n",
            ),
            (
                CommentSyntax::SlashSlash,
                "// >>> anvil-managed: repair\r\n",
                "// <<< anvil-managed: repair\r\n",
            ),
            (
                CommentSyntax::Xml,
                "<!-- >>> anvil-managed: repair -->\r\n",
                "<!-- <<< anvil-managed: repair -->\r\n",
            ),
        ] {
            let catalog = Catalog::builder(CliMeta::new("anvil"))
                .with_artifact(Artifact::region(RegionSpec {
                    host: HostSelector::Path("host.txt".to_owned()),
                    id: RegionId::new("repair"),
                    body: "generated\n".to_owned(),
                    syntax,
                }))
                .build()
                .unwrap();
            // An opener whose closer is gone, and a closer that precedes the
            // only opener -- neither yields a pair.
            for input in [format!("{open}generated\r\nuser\r\n"), format!("{close}user\r\n{open}")] {
                let tmp = empty_workspace();
                let path = tmp.path().join("host.txt");
                write(&path, &input);

                let outcome = run_update(&catalog, &local_only(), tmp.path()).unwrap();

                let refusal = outcome
                    .plan
                    .refusals()
                    .first()
                    .unwrap_or_else(|| panic!("an unprovable boundary must be refused; got {:#?}", outcome.plan.refusals()))
                    .clone();
                assert!(
                    refusal.contains("do not form a matching pair") || refusal.contains("sentinel"),
                    "the refusal must name the marker fault: {refusal}"
                );
                assert!(
                    !refusal.contains("Reconcile the hand-written table"),
                    "no table is involved in a marker fault: {refusal}"
                );
                assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    input,
                    "the host must be left exactly as found, markers included"
                );
                // The generated body must not have been duplicated beside itself.
                assert_eq!(
                    fs::read_to_string(&path).unwrap().matches("generated").count(),
                    input.matches("generated").count()
                );

                // And a re-run must not quietly do it either.
                let repeated = run_update(&catalog, &local_only(), tmp.path()).unwrap();
                assert_eq!(
                    repeated.plan.refusals().len(),
                    1,
                    "the refusal repeats rather than resolving itself"
                );
                assert_eq!(fs::read_to_string(&path).unwrap(), input);
            }
        }
    }

    #[test]
    fn retired_xml_region_is_removed_with_surrounding_content_preserved() {
        let host = "<Project>\n<!-- >>> anvil-managed: projects -->\n  <Project Include=\"generated.proj\" />\n<!-- <<< anvil-managed: projects -->\n  <Target Name=\"User\" />\n</Project>\n";
        let mut previous = Manifest::default();
        previous.set_region("dirs.proj", "projects", checksum_str("  <Project Include=\"generated.proj\" />\n"));
        let mut hosts = memory_hosts();
        hosts.set("dirs.proj", host.to_owned());
        hosts.newlines.insert("dirs.proj".to_owned(), crate::region::text_newline(host));
        let mut plan = Plan::default();
        plan_removals(
            Path::new("in-memory-managed-region-tests"),
            &previous,
            &mut plan,
            &mut hosts,
            &ComposedHosts::default(),
        )
        .unwrap();

        assert_eq!(plan.refusals().len(), 0);
        assert_eq!(plan.items()[0].decision, Decision::Remove);
        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some("<Project>\n  <Target Name=\"User\" />\n</Project>\n")
        );
    }

    #[test]
    fn retirement_uses_recorded_checksum_to_disambiguate_marker_syntax() {
        let host = "# >>> anvil-managed: retired\nhash body\n# <<< anvil-managed: retired\n\
                    // >>> anvil-managed: retired\nslash body\n// <<< anvil-managed: retired\n";
        let mut previous = Manifest::default();
        previous.set_region("host.txt", "retired", checksum_str("slash body\n"));
        let mut hosts = memory_hosts();
        hosts.set("host.txt", host.to_owned());
        hosts.newlines.insert("host.txt".to_owned(), crate::region::text_newline(host));
        let mut plan = Plan::default();

        plan_removals(
            Path::new("in-memory-managed-region-tests"),
            &previous,
            &mut plan,
            &mut hosts,
            &ComposedHosts::default(),
        )
        .unwrap();

        assert_eq!(plan.items()[0].decision, Decision::Remove);
        assert_eq!(
            plan.items()[0].spliced_host.as_deref(),
            Some("# >>> anvil-managed: retired\nhash body\n# <<< anvil-managed: retired\n")
        );
    }

    #[test]
    fn retirement_refuses_complete_and_malformed_evidence_in_different_syntaxes() {
        for malformed in [
            "// >>> anvil-managed: retired\n// >>> anvil-managed: retired\nowned body\n// <<< anvil-managed: retired\n",
            "// >>> anvil-managed: retired\nowned body\n",
        ] {
            let host = format!("# >>> anvil-managed: retired\n# <<< anvil-managed: retired\n{malformed}");
            let mut hosts = memory_hosts();
            hosts.set("host.txt", host);

            assert_eq!(
                recorded_region_syntax(
                    Path::new("in-memory-managed-region-tests"),
                    &mut hosts,
                    "host.txt",
                    "retired",
                    &checksum_str("owned body\n"),
                )
                .unwrap_err()
                .to_string(),
                "managed region 'retired' in 'host.txt' has ambiguous marker lines in multiple comment syntaxes"
            );
        }
    }

    #[test]
    fn ambiguous_retirement_refuses_only_that_region_and_plans_unrelated_artifacts() {
        let host = "# >>> anvil-managed: retired\nsame body\n# <<< anvil-managed: retired\n\
                    // >>> anvil-managed: retired\nsame body\n// <<< anvil-managed: retired\n";
        let mut previous = Manifest::default();
        previous.set_region("host.txt", "retired", checksum_str("same body\n"));
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::region(campaign_region("other.txt", "unrelated", "generated\n")))
            .build()
            .unwrap();
        let mut hosts = memory_hosts();
        hosts.set("host.txt", host.to_owned());
        hosts.set("other.txt", String::new());

        let plan = build_plan_with_hosts(
            Path::new("in-memory-managed-region-tests"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &previous,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();

        assert_eq!(plan.refusals().len(), 1);
        assert_eq!(
            plan.refusals()[0],
            "Refused to manage host.txt [retired]: managed region 'retired' in 'host.txt' has multiple marker syntaxes whose bodies match the recorded checksum. \
             This region was left unchanged; other regions in the same file and other artifacts may still be updated. Identify the marker pair whose body matches \
             the recorded generated content and remove only competing marker lines while preserving their bodies. If XML tokenization failed, repair the \
             repository-owned XML first so anvil can inspect the complete host, then retry."
        );
        assert!(plan.items().iter().any(|item| {
            item.target
                == Target::Region {
                    host: "other.txt".to_owned(),
                    id: "unrelated".to_owned(),
                }
                && item.decision == Decision::Write
        }));
        let recorded = checksum_str("same body\n");
        assert_eq!(
            plan.projected_manifest(&previous).region_checksum("host.txt", "retired"),
            Some(recorded.as_str())
        );
    }

    #[test]
    fn retirement_refuses_multiple_checksum_matching_syntaxes() {
        let host = "# >>> anvil-managed: retired\nsame body\n# <<< anvil-managed: retired\n\
                    // >>> anvil-managed: retired\nsame body\n// <<< anvil-managed: retired\n";
        let mut hosts = memory_hosts();
        hosts.set("host.txt", host.to_owned());

        assert_eq!(
            recorded_region_syntax(
                Path::new("in-memory-managed-region-tests"),
                &mut hosts,
                "host.txt",
                "retired",
                &checksum_str("same body\n"),
            )
            .unwrap_err()
            .to_string(),
            "managed region 'retired' in 'host.txt' has multiple marker syntaxes whose bodies match the recorded checksum"
        );
    }

    #[test]
    fn retirement_refuses_when_xml_tokenization_hides_marker_lines() {
        let host = "<root>\n<broken attr=>\n<!-- >>> anvil-managed: settings -->\n  <generated />\n<!-- <<< anvil-managed: settings -->\n</root>\n";
        let mut hosts = memory_hosts();
        hosts.set("config.xml", host.to_owned());

        assert_eq!(
            recorded_region_syntax(
                Path::new("in-memory-managed-region-tests"),
                &mut hosts,
                "config.xml",
                "settings",
                &checksum_str("  <generated />\n"),
            )
            .unwrap_err()
            .to_string(),
            "managed region 'settings' in 'config.xml' has XML marker-shaped lines after an XML tokenization failure, so absence cannot be proven"
        );
        assert_eq!(hosts.cached("config.xml").as_deref(), Some(host));
    }

    #[test]
    fn retirement_inference_refusal_explains_malformed_xml_recovery() {
        let host = "<root>\n<broken attr=>\n<!-- >>> anvil-managed: settings -->\n  <generated />\n<!-- <<< anvil-managed: settings -->\n</root>\n";
        let mut previous = Manifest::default();
        previous.set_region("config.xml", "settings", checksum_str("  <generated />\n"));
        let mut hosts = memory_hosts();
        hosts.set("config.xml", host.to_owned());
        let mut plan = Plan::default();

        plan_removals(
            Path::new("in-memory-managed-region-tests"),
            &previous,
            &mut plan,
            &mut hosts,
            &ComposedHosts::default(),
        )
        .unwrap();

        assert_eq!(
            plan.refusals(),
            &["Refused to manage config.xml [settings]: managed region 'settings' in 'config.xml' has XML marker-shaped lines after an XML tokenization failure, so \
               absence cannot be proven. This region was left unchanged; other regions in the same file and other artifacts may still be updated. Identify the marker \
               pair whose body matches the recorded generated content and remove only competing marker lines while preserving their bodies. If XML tokenization failed, \
               repair the repository-owned XML first so anvil can inspect the complete host, then retry."
                .to_owned()]
        );
    }

    #[test]
    fn retirement_ignores_xml_marker_shaped_text_inside_toml_strings() {
        let host = "# >>> anvil-managed: settings\nowned = true\n# <<< anvil-managed: settings\n\
                    text = '''\n<!-- >>> anvil-managed: settings -->\nuser text\n<!-- <<< anvil-managed: settings -->\n'''\n";
        let mut hosts = memory_hosts();
        hosts.set("config.toml", host.to_owned());

        assert_eq!(
            recorded_region_syntax(
                Path::new("in-memory-managed-region-tests"),
                &mut hosts,
                "config.toml",
                "settings",
                &checksum_str("owned = true\n"),
            )
            .unwrap(),
            CommentSyntax::Hash
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem")]
    #[test]
    fn marker_cleanup_does_not_accept_body_edits_or_unmanaged_conflicts() {
        let tmp = empty_workspace();
        let path = tmp.path().join("deny.toml");
        let catalog = one_region_catalog("deny.toml", "repair", "[advisories]\nyanked = \"deny\"\n");
        run_update(&catalog, &local_only(), tmp.path()).unwrap();
        let original = Manifest::load(tmp.path()).unwrap().regions;
        let open = "# >>> anvil-managed: repair\n";
        let close = "# <<< anvil-managed: repair\n";
        for input in [
            format!("{open}[advisories]\nyanked = \"warn\"\n{open}{close}"),
            format!("{open}[advisories]\nyanked = \"warn\"\n"),
        ] {
            write(&path, &input);
            let outcome = run_update(&catalog, &local_only(), tmp.path()).unwrap();
            assert_eq!(outcome.plan.refusals().len(), 1);
            assert_eq!(Manifest::load(tmp.path()).unwrap().regions, original);
            let output = fs::read_to_string(&path).unwrap();
            assert_eq!(
                output.parse::<toml_edit::DocumentMut>().unwrap()["advisories"]["yanked"].as_str(),
                Some("warn")
            );
            assert!(!tmp.path().join("deny.toml.anvil-proposed").exists());
            assert_eq!(run_update(&catalog, &local_only(), tmp.path()).unwrap().plan.refusals().len(), 1);
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem")]
    #[test]
    fn edited_retirement_repeats_until_restored_emptied_or_removed() {
        for recovery in ["[old]\na = 1\n", " \t\n", ""] {
            let tmp = empty_workspace();
            let path = tmp.path().join("shared.toml");
            let old = one_region_catalog("shared.toml", "old", "[old]\na = 1\n");
            run_update(&old, &local_only(), tmp.path()).unwrap();
            let previous = Manifest::load(tmp.path()).unwrap().regions;
            let next = one_region_catalog("shared.toml", "new", "[new]\nb = 2\n");
            write(&path, &upsert_region("", "old", "[old]\na = 9\n", CommentSyntax::Hash).unwrap());
            for _ in 0..2 {
                let outcome = run_update(&next, &local_only(), tmp.path()).unwrap();
                assert_eq!(outcome.plan.refusals().len(), 1);
                let manifest = Manifest::load(tmp.path()).unwrap();
                for (key, checksum) in &previous {
                    assert_eq!(manifest.regions.get(key), Some(checksum));
                }
                let output = fs::read_to_string(&path).unwrap();
                let parsed = output.parse::<toml_edit::DocumentMut>().unwrap();
                assert_eq!(parsed["old"]["a"].as_integer(), Some(9));
                assert_eq!(parsed["new"]["b"].as_integer(), Some(2));
            }
            let current = fs::read_to_string(&path).unwrap();
            let reconciled = if recovery.is_empty() {
                remove_region(&current, "old", CommentSyntax::Hash).unwrap()
            } else {
                upsert_region(&current, "old", recovery, CommentSyntax::Hash).unwrap()
            };
            write(&path, &reconciled);
            assert_eq!(run_update(&next, &local_only(), tmp.path()).unwrap().plan.refusals().len(), 0);
            assert!(!Manifest::load(tmp.path()).unwrap().regions.keys().any(|key| key.id == "old"));
            assert!(!run_update(&next, &local_only(), tmp.path()).unwrap().plan.has_changes());
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem")]
    #[test]
    fn retired_duplicate_pairs_expose_user_settings_before_adoption() {
        for value in [2, 9] {
            let tmp = empty_workspace();
            let path = tmp.path().join("shared.toml");
            let old = one_region_catalog("shared.toml", "old", "[old]\na = 1\n");
            run_update(&old, &local_only(), tmp.path()).unwrap();
            let input = format!(
                "{}\n{}",
                fs::read_to_string(&path).unwrap(),
                upsert_region("", "old", &format!("[new]\nb = {value}\n"), CommentSyntax::Hash).unwrap()
            );
            write(&path, &input);
            let before = input.parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(before["new"]["b"].as_integer(), Some(value));
            let next = one_region_catalog("shared.toml", "new", "[new]\nb = 2\n");
            for _ in 0..2 {
                let outcome = run_update(&next, &local_only(), tmp.path()).unwrap();
                assert_eq!(outcome.plan.refusals().len(), usize::from(value != 2));
                let output = fs::read_to_string(&path).unwrap();
                let after = output.parse::<toml_edit::DocumentMut>().unwrap();
                assert_eq!(after["new"]["b"].as_integer(), before["new"]["b"].as_integer());
                assert!(!after.contains_key("old"));
                let tracked = Manifest::load(tmp.path()).unwrap().regions;
                assert!(!tracked.keys().any(|key| key.id == "old"));
                assert_eq!(tracked.len(), usize::from(value == 2));
            }
        }
    }

    fn local_only() -> Cli {
        Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        }
    }

    fn empty_catalog() -> Catalog {
        Catalog::builder(test_cli()).build().unwrap()
    }

    #[test]
    fn survivor_live_syntax_refusals_never_publish_a_retirement_marker_repair() {
        let mut live = campaign_region("host.txt", "live", "new\n");
        live.syntax = CommentSyntax::SlashSlash;
        let catalog = Catalog::builder(test_cli()).with_artifact(Artifact::region(live)).build().unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region("host.txt", "live", checksum_str("body\n"));
        let mut hosts = memory_hosts();
        hosts.set(
            "host.txt",
            "# >>> anvil-managed: live\n# >>> anvil-managed: live\nbody\n# <<< anvil-managed: live\n".to_owned(),
        );
        let plan = build_plan_with_hosts(
            Path::new("in-memory-live-syntax"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        assert_eq!(plan.refusals().len(), 1);
        assert!(plan.items().iter().all(|item| item.spliced_host.is_none()));
        assert!(plan.items().iter().all(|item| item.decision != Decision::Write));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "native/cargo-careful retain publication ordering across hosts; focused retirement, refusal and planning tests remain interpreted"
    )]
    fn survivor_retirement_repairs_precede_live_writes_even_after_an_unrelated_refusal() {
        let catalog = Catalog::builder(test_cli())
            .with_artifact(Artifact::region(campaign_region("z.txt", "live", "new\n")))
            .build()
            .unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region("a.txt", "retired", checksum_str("same\n"));
        manifest.set_region("z.txt", "retired", checksum_str("body\n"));
        let mut hosts = memory_hosts();
        hosts.set(
            "a.txt",
            "# >>> anvil-managed: retired\nsame\n# <<< anvil-managed: retired\n\
                    // >>> anvil-managed: retired\nsame\n// <<< anvil-managed: retired\n"
                .to_owned(),
        );
        hosts.set(
            "z.txt",
            "# >>> anvil-managed: retired\n# >>> anvil-managed: retired\nbody\n# <<< anvil-managed: retired\n".to_owned(),
        );
        let plan = build_plan_with_hosts(
            Path::new("in-memory-retirement-order"),
            &Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table: false,
            },
            &manifest,
            &[],
            &catalog,
            &mut hosts,
        )
        .unwrap();
        let first_write = plan
            .items()
            .iter()
            .find(|item| item.decision == Decision::Write && matches!(&item.target, Target::Region { host, .. } if host == "z.txt"))
            .unwrap();
        assert_eq!(
            first_write.spliced_host.as_deref(),
            Some("# >>> anvil-managed: retired\nbody\n# <<< anvil-managed: retired\n")
        );
    }

    fn campaign_region(host: &str, id: &'static str, body: &str) -> RegionSpec {
        RegionSpec {
            host: HostSelector::Path(host.into()),
            id: RegionId::new(id),
            body: body.into(),
            syntax: CommentSyntax::Hash,
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn planning_propagates_every_case_resolution_failure_boundary() {
        let tmp = empty_workspace();
        fs::write(tmp.path().join("blocked"), "").expect("blocking path exists");
        let workspace = workspace::load_workspace(tmp.path()).expect("fixture workspace loads");
        for artifact in [
            Artifact::owned_file("blocked/file", "body"),
            Artifact::region(campaign_region("blocked/host", "region", "body")),
        ] {
            let catalog = Catalog::builder(CliMeta::new("anvil"))
                .with_artifact(artifact)
                .build()
                .expect("fixture catalog is valid");
            build_plan(tmp.path(), &workspace, &Manifest::default(), &[], &catalog)
                .expect_err("owned and live region resolution errors propagate through planning");
        }
        let mut manifest = Manifest::default();
        manifest.set_region("blocked/host", "retired", "checksum");
        build_plan(tmp.path(), &workspace, &manifest, &[], &empty_catalog()).expect_err("retired marker resolution errors propagate");
        for regions in [false, true] {
            let mut manifest = Manifest::default();
            if regions {
                manifest.set_region("blocked/host", "retired", "checksum");
            } else {
                manifest.files.insert("blocked/file".into(), "checksum".into());
                build_plan(tmp.path(), &workspace, &manifest, &[], &empty_catalog())
                    .expect_err("the full plan propagates removal failures");
            }
            plan_removals(
                tmp.path(),
                &manifest,
                &mut Plan::default(),
                &mut HostTextCache::default(),
                &ComposedHosts::default(),
            )
            .expect_err("retired file/region resolution errors propagate");
        }
        push_region_at(
            tmp.path(),
            &Manifest::default(),
            &mut Plan::default(),
            &mut HostTextCache::default(),
            &mut ComposedHosts::default(),
            "blocked/host",
            &campaign_region("blocked/host", "region", "body"),
        )
        .expect_err("single-host region resolution errors propagate");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn live_region_discovery_continues_after_owned_file_artifacts() {
        let tmp = empty_workspace();
        let workspace = workspace::load_workspace(tmp.path()).expect("fixture workspace loads");
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::owned_file("owned", "body"))
            .with_artifact(Artifact::region(campaign_region("host", "region", "body")))
            .build()
            .expect("fixture catalog is valid");
        assert_eq!(
            live_region_keys(tmp.path(), &workspace, &catalog, &HostTextCache::default()).expect("region discovery succeeds"),
            BTreeSet::from([("host".to_owned(), "region".to_owned())])
        );
    }

    #[test]
    fn manifest_comparison_preserves_read_errors_absence_and_line_ending_equivalence() {
        let error = manifest_matches(Err(ohno::app_err!("lock read unavailable")), "expected").expect_err("lock read errors propagate");
        assert!(error.to_string().contains("lock read unavailable"), "{error}");
        assert!(!manifest_matches(Ok(None), "").expect("absent lock is not current"));
        assert!(manifest_matches(Ok(Some("same\r\n".into())), "same\n").expect("line endings are normalized"));
        assert!(!manifest_matches(Ok(Some("other\n".into())), "same\n").expect("different locks are not current"));
    }

    #[test]
    fn emptied_owned_regions_remain_retiring_after_the_checksum_changes() {
        let text = "# >>> anvil-managed: retired\n \t\n# <<< anvil-managed: retired\n";
        let mut previous = Manifest::default();
        previous.set_region("host", "retired", "original-render-checksum");
        let retiring = ComposedHosts::default().retiring_regions(&previous, "host", text, CommentSyntax::Hash);
        assert_eq!(retiring, BTreeSet::from(["retired".to_owned()]));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn retirement_skips_refused_hosts_but_composes_all_later_removals_in_cache() {
        let tmp = empty_workspace();
        let body = "old\n";
        let text =
            "# >>> anvil-managed: first\nold\n# <<< anvil-managed: first\n# >>> anvil-managed: second\nold\n# <<< anvil-managed: second\n";
        write(&tmp.path().join("later"), text);
        write(&tmp.path().join("blocked"), text);
        let mut previous = Manifest::default();
        previous.set_region("blocked", "first", checksum_str(body));
        previous.set_region("later", "first", checksum_str(body));
        previous.set_region("later", "second", checksum_str(body));
        let mut composed = ComposedHosts::default();
        composed
            .states
            .insert("blocked".into(), ComposedHostState::Unsafe("refused".into()));
        let mut plan = Plan::default();
        let mut hosts = HostTextCache::default();
        plan_removals(tmp.path(), &previous, &mut plan, &mut hosts, &composed).expect("nonrefused regions retire");
        assert_eq!(plan.items().len(), 2);
        assert!(plan.items().iter().all(|item| item.decision == Decision::Remove));
        let remaining = hosts.cached("later").expect("removal caches the resulting host");
        assert!(!remaining.contains("anvil-managed"));
        assert!(!remaining.contains("old"));
        assert!(!hosts.texts.contains_key("blocked"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn edited_legacy_lints_emit_one_refusal_for_all_replacement_regions() {
        let tmp = empty_workspace();
        let manifest_path = tmp.path().join("Cargo.toml");
        let mut text = fs::read_to_string(&manifest_path).expect("workspace manifest exists");
        text.push_str("# >>> anvil-managed: anvil-workspace-lints\n[workspace.lints]\nrust.changed = 'warn'\n# <<< anvil-managed: anvil-workspace-lints\n");
        write(&manifest_path, &text);
        let mut manifest = Manifest::default();
        manifest.set_region("Cargo.toml", "anvil-workspace-lints", "not-the-current-checksum");
        manifest.save(tmp.path()).expect("legacy ownership is recorded");
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::region(campaign_region(
                "Cargo.toml",
                "anvil-workspace-rust-lints",
                "[workspace.lints.rust]\nchanged='warn'\n",
            )))
            .with_artifact(Artifact::region(campaign_region(
                "Cargo.toml",
                "anvil-workspace-clippy-lints",
                "[workspace.lints.clippy]\nother='warn'\n",
            )))
            .build()
            .expect("replacement catalog is valid");
        let result = run_update(
            &catalog,
            &Cli {
                dry_run: true,
                ..local_only()
            },
            tmp.path(),
        )
        .expect("edited legacy contents are a refusal, not a run error");
        assert_eq!(result.plan.refusals().len(), 1);
        assert_eq!(fs::read_to_string(&manifest_path).expect("host remains readable"), text);
    }

    // Command-boundary and error-propagation contracts.

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn run_update_propagates_manifest_load_failures() {
        let tmp = empty_workspace();
        write(&Manifest::path_for(tmp.path()), "not valid manifest TOML");

        let err = run_update(&empty_catalog(), &local_only(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("failed to parse manifest"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn run_update_propagates_workspace_load_failures() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("Cargo.toml"), "[workspace]\nresolver = \"2\"\nmembers = 7\n");

        let err = run_update(&empty_catalog(), &local_only(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("members"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn run_update_propagates_file_application_failures() {
        let tmp = empty_workspace();
        let catalog = Catalog::builder(crate::catalog::CliMeta::new("anvil"))
            .with_artifact(Artifact::owned_file("generated.txt", "generated\n"))
            .build()
            .unwrap();
        fs::create_dir(tmp.path().join("generated.txt.anvil-tmp")).unwrap();

        let err = run_update(&catalog, &local_only(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("failed to clear"), "{err}");
        assert!(!tmp.path().join("generated.txt").exists());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn run_update_propagates_manifest_save_failures() {
        let tmp = empty_workspace();
        fs::create_dir(tmp.path().join(".anvil")).unwrap();
        fs::create_dir(Manifest::path_for(tmp.path()).with_extension("toml.tmp")).unwrap();

        let err = run_update(&empty_catalog(), &local_only(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("failed to clear"), "{err}");
        assert!(!Manifest::path_for(tmp.path()).exists());
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn build_plan_propagates_retired_marker_read_failures() {
        let tmp = empty_workspace();
        let mut manifest = Manifest::default();
        manifest.set_region("host.txt", "retired", "sha256:body");
        manifest.save(tmp.path()).unwrap();
        fs::create_dir(tmp.path().join("host.txt")).unwrap();

        let err = run_update(&empty_catalog(), &local_only(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("host.txt"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn live_non_hash_regions_are_not_pre_repaired_as_hash_regions() {
        let tmp = empty_workspace();
        let host = concat!(
            "# >>> anvil-managed: live\n",
            "# >>> anvil-managed: live\n",
            "hash body\n",
            "# <<< anvil-managed: live\n",
            "// >>> anvil-managed: live\n",
            "slash body\n",
            "// <<< anvil-managed: live\n",
        );
        write(&tmp.path().join("host.txt"), host);
        let mut manifest = Manifest::default();
        manifest.set_region("host.txt", "live", checksum_str("slash body\n"));
        manifest.save(tmp.path()).unwrap();
        let catalog = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("host.txt".to_owned()),
                id: RegionId::new("live"),
                body: "slash body\n".to_owned(),
                syntax: CommentSyntax::SlashSlash,
            }))
            .build()
            .unwrap();
        let args = Cli {
            dry_run: true,
            ..local_only()
        };

        let outcome = run_update(&catalog, &args, tmp.path()).unwrap();
        let host_items: Vec<_> = outcome
            .plan
            .items()
            .iter()
            .filter(|item| {
                item.target
                    == Target::Region {
                        host: "host.txt".to_owned(),
                        id: "live".to_owned(),
                    }
            })
            .collect();

        assert_eq!(host_items.len(), 1, "the live region must not receive a hash-marker repair");
        assert_eq!(host_items[0].decision, Decision::InSync);
        assert_eq!(fs::read_to_string(tmp.path().join("host.txt")).unwrap(), host);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn build_plan_propagates_owned_file_read_failures() {
        let tmp = empty_workspace();
        fs::create_dir(tmp.path().join("generated.txt")).unwrap();
        let catalog = Catalog::builder(crate::catalog::CliMeta::new("anvil"))
            .with_artifact(Artifact::owned_file("generated.txt", "generated\n"))
            .build()
            .unwrap();

        let err = run_update(&catalog, &local_only(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("generated.txt"), "{err}");
    }

    // Host-cache and composed-host preparation contracts.

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn host_text_cache_records_missing_hosts_and_their_default_newline() {
        let tmp = TempDir::new().unwrap();
        let mut hosts = HostTextCache::default();

        assert_eq!(hosts.get_or_read(tmp.path(), "missing.txt").unwrap(), None);
        assert_eq!(hosts.newlines.get("missing.txt"), Some(&"\n"));
        assert_eq!(hosts.texts.get("missing.txt"), Some(&None));

        fs::create_dir(tmp.path().join("missing.txt")).unwrap();
        assert_eq!(
            hosts.get_or_read(tmp.path(), "missing.txt").unwrap(),
            None,
            "the cached absence must prevent a second disk read"
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn host_text_cache_propagates_initial_read_failures() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("host.txt")).unwrap();

        let err = HostTextCache::default().get_or_read(tmp.path(), "host.txt").unwrap_err();

        assert!(err.to_string().contains("host.txt"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn push_region_propagates_marker_repair_failures() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("host.txt")).unwrap();
        let spec = RegionSpec {
            host: HostSelector::Path("host.txt".to_owned()),
            id: crate::catalog::RegionId::new("test"),
            body: "generated\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };

        let err = push_region_at(
            tmp.path(),
            &Manifest::default(),
            &mut Plan::default(),
            &mut HostTextCache::default(),
            &mut ComposedHosts::default(),
            "host.txt",
            &spec,
        )
        .unwrap_err();

        assert!(err.to_string().contains("host.txt"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn composed_host_preparation_propagates_marker_repair_failures() {
        let tmp = TempDir::new().unwrap();
        let declared = crate::anvil::artifacts::container::composed_host();
        fs::create_dir_all(tmp.path().join(declared.path)).unwrap();
        let spec = RegionSpec {
            host: HostSelector::Path(declared.path.to_owned()),
            id: crate::catalog::RegionId::new(declared.order[0]),
            body: "generated\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };

        let err = settle_composed_host(
            tmp.path(),
            &Manifest::default(),
            &mut Plan::default(),
            &mut HostTextCache::default(),
            &mut ComposedHosts::default(),
            declared.path,
            &spec,
        )
        .unwrap_err();

        assert!(err.to_string().contains(declared.path), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn composed_host_preparation_propagates_the_final_host_read_failure() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("host.txt")).unwrap();
        let declared = ComposedHost {
            path: "host.txt",
            scaffold: "",
            order: &[],
        };

        let result = prepare_composed_host(
            tmp.path(),
            &Manifest::default(),
            &mut Plan::default(),
            &mut HostTextCache::default(),
            declared,
            "host.txt",
        );
        let Err(err) = result else {
            panic!("a directory cannot be read as composed-host text");
        };

        assert!(err.to_string().contains("host.txt"), "{err}");
    }

    #[test]
    fn an_unsafe_composed_host_is_reported_only_once() {
        let declared = crate::anvil::artifacts::container::composed_host();
        let spec = RegionSpec {
            host: HostSelector::Path(declared.path.to_owned()),
            id: crate::catalog::RegionId::new(declared.order[0]),
            body: "generated\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let mut plan = Plan::default();
        let mut hosts = HostTextCache::default();
        let mut composed = ComposedHosts::default();
        composed
            .states
            .insert(declared.path.to_owned(), ComposedHostState::Unsafe("broken order".to_owned()));

        assert!(
            !settle_composed_host(
                Path::new("."),
                &Manifest::default(),
                &mut plan,
                &mut hosts,
                &mut composed,
                declared.path,
                &spec,
            )
            .unwrap()
        );
        assert!(
            !settle_composed_host(
                Path::new("."),
                &Manifest::default(),
                &mut plan,
                &mut hosts,
                &mut composed,
                declared.path,
                &spec,
            )
            .unwrap()
        );
        assert_eq!(plan.refusals().len(), 1);
        assert!(composed.reported.contains(declared.path));
    }

    #[test]
    fn malformed_marker_refusals_distinguish_live_and_retired_regions() {
        let text = "# >>> anvil-managed: test\ngenerated\n";

        for (retiring, expected, rejected) in [
            (
                false,
                "this region's marker lines do not form a matching pair",
                "this retired managed region",
            ),
            (
                true,
                "this retired managed region has marker lines that do not form a matching pair",
                "this region's marker lines",
            ),
        ] {
            let mut plan = Plan::default();
            let mut hosts = memory_hosts();
            hosts.set("host.txt", text.to_owned());
            assert!(
                !repair_or_refuse(
                    Path::new("workspace"),
                    &mut plan,
                    &mut hosts,
                    "host.txt",
                    "test",
                    CommentSyntax::Hash,
                    retiring,
                )
                .unwrap()
            );
            let refusal = &plan.refusals()[0];
            assert!(refusal.contains(expected), "{refusal}");
            assert!(!refusal.contains(rejected), "{refusal}");
        }
    }

    #[test]
    fn planning_a_live_region_reports_live_marker_refusal() {
        let text = "# >>> anvil-managed: test\ngenerated\n";
        let mut hosts = memory_hosts();
        hosts.set("host.txt", text.to_owned());
        let spec = RegionSpec {
            host: HostSelector::Path("host.txt".to_owned()),
            id: crate::catalog::RegionId::new("test"),
            body: "replacement\n".to_owned(),
            syntax: CommentSyntax::Hash,
        };
        let mut plan = Plan::default();

        push_region_at(
            Path::new("workspace"),
            &Manifest::default(),
            &mut plan,
            &mut hosts,
            &mut ComposedHosts::default(),
            "host.txt",
            &spec,
        )
        .unwrap();

        assert_eq!(plan.refusals().len(), 1);
        let refusal = &plan.refusals()[0];
        assert!(
            refusal.contains("this region's marker lines do not form a matching pair"),
            "{refusal}"
        );
        assert!(!refusal.contains("retired managed region"), "{refusal}");
        assert_eq!(hosts.cached("host.txt").as_deref(), Some(text));
    }

    // Lock ownership, workspace lookup, and process-exit contracts.

    fn seed_lock_owner(root: &Path, tool: &str) {
        let m = Manifest {
            tool: Some(tool.to_owned()),
            ..Manifest::default()
        };
        m.save(root).unwrap();
    }

    #[cfg_attr(miri, ignore = "canonicalizes a missing workspace; miri isolation forbids it")]
    #[test]
    fn workspace_lookup_failure_is_returned_instead_of_panicking() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing-workspace");
        let err = run_update(&Catalog::anvil(), &local_only(), &missing).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("cannot canonicalize start path"), "{message}");
        assert!(message.contains(&missing.display().to_string()), "{message}");
    }

    #[test]
    fn run_propagates_current_directory_failures() {
        let error = std::io::Error::new(std::io::ErrorKind::NotFound, "working directory disappeared");
        let err = run_with_current_dir(&Catalog::anvil(), &local_only(), Err(error)).unwrap_err();
        assert!(err.to_string().contains("working directory disappeared"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn run_returns_the_observable_process_exit_code() {
        let changed = empty_workspace();
        let mut dry_run = local_only();
        dry_run.dry_run = true;
        assert_eq!(
            run_with_current_dir(&Catalog::anvil(), &dry_run, Ok(changed.path().to_owned())).unwrap(),
            1
        );
        assert!(!Manifest::path_for(changed.path()).exists());

        let clean = empty_workspace();
        assert_eq!(
            run_with_current_dir(&Catalog::anvil(), &local_only(), Ok(clean.path().to_owned())).unwrap(),
            0
        );
        assert_eq!(
            run_with_current_dir(&Catalog::anvil(), &dry_run, Ok(clean.path().to_owned())).unwrap(),
            0
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn guard_allows_matching_tool() {
        let tmp = empty_workspace();
        seed_lock_owner(tmp.path(), "anvil");
        let outcome = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap();
        assert!(outcome.applied);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn guard_refuses_mismatched_tool_and_writes_nothing() {
        let tmp = empty_workspace();
        seed_lock_owner(tmp.path(), "forge2");
        let err = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("managed by 'forge2'"), "got: {msg}");
        assert!(msg.contains("--force"), "refusal should suggest --force; got: {msg}");
        assert!(!tmp.path().join(".anvil/anvil.just").exists(), "guard must write nothing");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn guard_refuses_before_workspace_parsing() {
        // A root that `find_workspace_root` accepts (it declares
        // `[workspace]`) but that `load_workspace` would reject (the explicit
        // member `crates/missing` does not exist). With a lock naming a
        // different tool, the guard must fire first: the refusal — not a
        // workspace-parse error — is what surfaces. This pins the ordering
        // (guard runs immediately after loading the lock, before
        // `load_workspace`).
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/missing\"]\n",
        );
        seed_lock_owner(root, "forge2");

        let err = run_update(&Catalog::anvil(), &local_only(), root).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("managed by 'forge2'"),
            "guard must refuse before workspace parsing; got: {msg}"
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn guard_refuses_mismatched_tool_under_dry_run() {
        let tmp = empty_workspace();
        seed_lock_owner(tmp.path(), "forge2");
        let args = Cli {
            dry_run: true,
            ..local_only()
        };
        let err = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("managed by 'forge2'"));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn force_switches_ownership_and_rewrites_provenance() {
        let tmp = empty_workspace();
        seed_lock_owner(tmp.path(), "forge2");
        let args = Cli {
            force: true,
            ..local_only()
        };
        let catalog = Catalog::anvil();
        let outcome = run_update(&catalog, &args, tmp.path()).unwrap();
        assert!(outcome.applied, "force should proceed as a normal update");
        assert!(tmp.path().join(".anvil/anvil.just").is_file());
        let saved = Manifest::load(tmp.path()).unwrap();
        assert_eq!(saved.tool.as_deref(), Some("anvil"), "force rewrites the lock owner");
        assert_eq!(saved.catalog_checksum, Some(catalog.checksum()));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn legacy_lock_without_tool_is_not_blocked() {
        let tmp = empty_workspace();
        // A pre-split lock: rendered_by present, no `tool` field.
        std::fs::write(tmp.path().join(".anvil.lock"), "version = 1\nrendered_by = \"cargo-anvil 0.0.1\"\n").unwrap();
        let outcome = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap();
        assert!(outcome.applied, "a legacy lock with no tool must not trigger the guard");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn emptied_region_is_regenerated_on_second_run() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();

        let path = tmp.path().join("rustfmt.toml");
        let host = fs::read_to_string(&path).unwrap();
        let updated = crate::region::upsert_region(&host, region::RUSTFMT_REGION_ID, "", crate::region::CommentSyntax::Hash).unwrap();
        fs::write(&path, updated).unwrap();

        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let rustfmt_item = outcome
            .plan
            .items()
            .iter()
            .find(|i| {
                matches!(&i.target, crate::plan::Target::Region { host, id }
                    if host == "rustfmt.toml" && id == region::RUSTFMT_REGION_ID)
            })
            .expect("rustfmt region item missing from plan");
        assert_eq!(rustfmt_item.decision, crate::decision::Decision::Write);
        assert_eq!(fs::read_to_string(&path).unwrap(), host);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn user_edit_inside_region_is_refused_when_template_unchanged() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();

        let path = tmp.path().join("rustfmt.toml");
        let host = fs::read_to_string(&path).unwrap();
        let updated = crate::region::upsert_region(
            &host,
            region::RUSTFMT_REGION_ID,
            "edition = \"2021\"\n",
            crate::region::CommentSyntax::Hash,
        )
        .unwrap();
        fs::write(&path, updated).unwrap();

        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let rustfmt_item = outcome
            .plan
            .items()
            .iter()
            .find(|i| {
                matches!(&i.target, crate::plan::Target::Region { host, id }
                    if host == "rustfmt.toml" && id == region::RUSTFMT_REGION_ID)
            })
            .unwrap();
        assert_eq!(rustfmt_item.decision, crate::decision::Decision::LeaveAlone);
        assert_eq!(outcome.plan.refusals().len(), 1);
        let final_text = fs::read_to_string(&path).unwrap();
        assert!(final_text.contains("edition = \"2021\""));
    }

    /// Refusals repeat without advancing the last-rendered checksum.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn edited_region_refusal_repeats_until_reconciled() {
        use crate::checksum::checksum_str;
        use crate::manifest::{Manifest, RegionKey};

        let tmp = empty_workspace();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };

        // First update: write everything.
        let _ = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();

        // User edits the rustfmt region.
        let path = tmp.path().join("rustfmt.toml");
        let host = fs::read_to_string(&path).unwrap();
        let edited = crate::region::upsert_region(
            &host,
            region::RUSTFMT_REGION_ID,
            "edition = \"2021\"\n",
            crate::region::CommentSyntax::Hash,
        )
        .unwrap();
        fs::write(&path, edited).unwrap();

        // Simulate the template moving on by hand-editing the manifest's
        // recorded checksum for the region to a value other than what
        // the user has and other than the current template. That way
        // the next run sees D ≠ L ≠ T.
        let manifest_path = Manifest::path_for(tmp.path());
        let mut manifest = Manifest::load(tmp.path()).unwrap();
        let key = RegionKey {
            host: "rustfmt.toml".to_owned(),
            id: region::RUSTFMT_REGION_ID.to_owned(),
        };
        manifest.regions.insert(key.clone(), checksum_str("synthetic old template"));
        manifest.save(tmp.path()).unwrap();
        let _ = manifest_path; // sanity

        // User diverged and the template moved: refuse without proposing.
        let second = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let item = second
            .plan
            .items()
            .iter()
            .find(|i| {
                matches!(&i.target, crate::plan::Target::Region { host, id }
                    if host == "rustfmt.toml" && id == region::RUSTFMT_REGION_ID)
            })
            .unwrap();
        assert_eq!(item.decision, crate::decision::Decision::LeaveAlone);
        assert_eq!(second.plan.refusals().len(), 1);
        assert!(
            !tmp.path().join("rustfmt.toml.anvil-proposed").exists(),
            "managed regions never propose"
        );

        // Nothing changed, so the refusal must remain visible.
        let third = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let item = third
            .plan
            .items()
            .iter()
            .find(|i| {
                matches!(&i.target, crate::plan::Target::Region { host, id }
                    if host == "rustfmt.toml" && id == region::RUSTFMT_REGION_ID)
            })
            .unwrap();
        assert_eq!(
            item.decision,
            crate::decision::Decision::LeaveAlone,
            "the edited region is never rewritten"
        );
        assert_eq!(third.plan.refusals().len(), 1);
        assert_eq!(Manifest::load(tmp.path()).unwrap().regions[&key], manifest.regions[&key]);
        fs::write(&path, host).unwrap();
        let reconciled = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert_eq!(reconciled.plan.refusals().len(), 0);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn github_backend_writes_full_dotgithub_tree() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec!["github".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(outcome.applied);
        assert_eq!(outcome.backends, vec![Backend::GitHub]);
        for expected in [
            ".anvil/github/actions/setup/action.yml",
            ".anvil/github/actions/setup/just-problem-matcher.json",
            ".anvil/github/actions/run-group/action.yml",
            ".anvil/github/actions/report-status/action.yml",
            ".anvil/github/actions/impact/action.yml",
            ".github/workflows/anvil-pr-impl.yml",
            ".github/workflows/anvil-scheduled-impl.yml",
            ".github/workflows/anvil-pr.yml",
            ".github/workflows/anvil-scheduled.yml",
            ".github/skills/code-review/SKILL.md",
            ".github/skills/writing-tests/SKILL.md",
        ] {
            assert!(tmp.path().join(expected).is_file(), "expected '{expected}' after github update");
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn github_backend_idempotent() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec!["github".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let second = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(
            !second.plan.has_changes(),
            "second github run should be a no-op:\n{}",
            second.plan.summary(Some(&second.previous_manifest))
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn ado_backend_writes_full_pipelines_tree() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec!["ado".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(outcome.applied);
        assert_eq!(outcome.backends, vec![Backend::Ado]);
        for expected in [
            ".anvil/ado/steps/setup.yml",
            ".anvil/ado/steps/impact.yml",
            ".anvil/ado/steps/pr-fast.yml",
            ".anvil/ado/steps/pr-test.yml",
            ".anvil/ado/steps/pr-msrv.yml",
            ".anvil/ado/steps/pr-fuzzing.yml",
            ".anvil/ado/steps/pr-mutants.yml",
            ".anvil/ado/steps/pr-miri.yml",
            ".anvil/ado/steps/scheduled-test.yml",
            ".anvil/ado/steps/scheduled-advisories.yml",
            ".anvil/ado/steps/scheduled-runtime-analysis.yml",
            ".anvil/ado/steps/scheduled-exhaustive.yml",
            ".anvil/ado/pr.yml",
            ".anvil/ado/scheduled.yml",
            ".pipelines/anvil-pr.yml",
            ".pipelines/anvil-scheduled.yml",
        ] {
            assert!(tmp.path().join(expected).is_file(), "expected '{expected}' after ado update");
        }
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn both_backends_idempotent() {
        let tmp = empty_workspace();
        let args = Cli {
            backends: vec!["github".to_owned(), "ado".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        let second = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();
        assert!(!second.plan.has_changes());
    }

    #[test]
    fn spelling_migration_leftovers_are_noted_unless_spellotron_reads_them() {
        let notes = |files: &[(&str, &str)]| {
            let mut hosts = HostTextCache {
                read: |_| Ok(None),
                ..HostTextCache::default()
            };
            for (path, text) in files {
                hosts.texts.insert((*path).to_owned(), Some((*text).to_owned()));
            }
            let mut plan = Plan::default();
            note_spelling_migration_leftovers(Path::new("memory"), "Cargo.toml", &mut plan, &mut hosts).unwrap();
            plan.notes().to_vec()
        };
        let spelling = |config: &str| notes(&[(".spelling", "word\n"), ("spellotron.toml", config)]);

        assert_eq!(notes(&[]), Vec::<String>::new());
        let leftover = notes(&[("spellcheck.toml", "[Hunspell]\n")]);
        assert_eq!(leftover.len(), 1);
        assert!(leftover[0].contains("then delete spellcheck.toml"), "{leftover:?}");

        let unread = notes(&[(".spelling", "word\n")]);
        assert_eq!(unread.len(), 1);
        assert!(unread[0].contains("then delete .spelling"), "{unread:?}");
        for unreferenced in [
            "[vocabulary]\nword-files = [\"words.txt\"]\n",
            "[files]\nexclude = [\".spelling\"]\n",
            "[other.vocabulary]\nword-files = [\".spelling\"]\n",
            "[vocabulary]\nword-files = [\"../.spelling\"]\n",
            "[vocabulary]\nword-files = [\"a/../../.spelling\"]\n",
            "[vocabulary]\nword-files = [\"../other/.spelling\"]\n",
        ] {
            assert_eq!(spelling(unreferenced), unread, "{unreferenced}");
        }
        for referenced in [
            "[vocabulary]\nword-files = [\"words.txt\", \".spelling\"]\n",
            "[[overrides]]\npaths = [\"docs/**\"]\n\n[[overrides]]\npaths = [\"src/**\"]\n\n[overrides.vocabulary]\nword-files = [\"./.spelling\"]\n",
            "[vocabulary]\nword-files = ['.\\.spelling']\n",
            "[vocabulary]\nword-files = [\"x/../.spelling\"]\n",
            "[vocabulary]\nword-files = [\".//.spelling\"]\n",
            "[vocabulary]\nword-files = [\"../memory/.spelling\"]\n",
            "vocabulary = { word-files = [\".spelling\"] }\n",
            "overrides = [{ paths = [\"docs/**\"] }, { paths = [\"src/**\"], vocabulary = { word-files = [\".spelling\"] } }]\n",
            "not toml = [\n",
        ] {
            assert!(spelling(referenced).is_empty(), "{referenced}");
        }
        let manifest = |text: &str| notes(&[(".spelling", "word\n"), ("Cargo.toml", text)]);
        for referenced in [
            "[workspace.metadata.spellotron.vocabulary]\nword-files = [\".spelling\"]\n",
            "[package.metadata.spellotron]\nvocabulary.word-files = [\".spelling\"]\n",
            "not toml = [\n",
        ] {
            assert!(manifest(referenced).is_empty(), "{referenced}");
        }
        for unreferenced in [
            "[workspace.metadata.docs]\nword-files = [\".spelling\"]\n",
            "[package.metadata.docs.vocabulary]\nword-files = [\".spelling\"]\n",
        ] {
            assert_eq!(manifest(unreferenced), unread, "{unreferenced}");
        }
    }

    #[test]
    fn spelling_migration_leftovers_propagate_read_failures() {
        let files = [
            "spellcheck.toml",
            ".spelling",
            "spellotron.toml",
            "Cargo.toml",
            "rust/spellotron.toml",
            "rust/Cargo.toml",
        ];
        for unreadable in files {
            let mut hosts = HostTextCache {
                read: |path| Err(app_err!("unreadable {}", path.display())),
                ..HostTextCache::default()
            };
            for file in files.into_iter().take_while(|file| *file != unreadable) {
                let _ = hosts.texts.insert(
                    file.replace('/', std::path::MAIN_SEPARATOR_STR),
                    (file == ".spelling").then(|| "word\n".to_owned()),
                );
            }

            let result = note_spelling_migration_leftovers(Path::new("memory"), "rust/Cargo.toml", &mut Plan::default(), &mut hosts);

            assert_eq!(
                result.expect_err(unreadable).to_string(),
                format!(
                    "unreadable {}",
                    Path::new("memory")
                        .join(unreadable.replace('/', std::path::MAIN_SEPARATOR_STR))
                        .display()
                )
            );
        }
    }

    #[test]
    fn word_files_resolve_against_the_canonical_repository_root() {
        let windows = cfg!(windows);
        let root = if windows { r"\\?\C:\work\repo" } else { "/work/repo" };
        let names = |entry: &str| {
            let config = format!("[vocabulary]\nword-files = [{entry:?}]\n");
            reads_word_file(Some(&config), None, Path::new(root), ".spelling")
        };

        for entry in ["../repo/.spelling", "../../work/repo/.spelling", "/work/repo/.spelling"] {
            assert!(names(entry), "{entry}");
        }
        for entry in ["../.spelling", "../../../../.spelling", "/work/.spelling", "D:/work/repo/.spelling"] {
            assert!(!names(entry), "{entry}");
        }
        assert_eq!(names("c:/work/repo/.spelling"), windows);
        assert_eq!(
            resolved_path(Path::new(r"\\?\C:\work\repo"), ".spelling"),
            resolved_path(Path::new(r"C:\work\repo"), ".spelling")
        );
    }
    #[test]
    fn spelling_migration_leftovers_are_noted_only_when_the_catalog_manages_spellotron() {
        let notes = |catalog: &Catalog, has_workspace_table: bool| {
            let mut hosts = HostTextCache {
                read: |_| Ok(None),
                ..memory_hosts()
            };
            hosts.set("spellcheck.toml", "[Hunspell]\n".to_owned());
            let workspace = Workspace {
                members: Vec::new(),
                manifest_relpath: "Cargo.toml".to_owned(),
                has_workspace_table,
            };
            build_plan_with_hosts(Path::new("memory"), &workspace, &Manifest::default(), &[], catalog, &mut hosts)
                .unwrap()
                .notes()
                .len()
        };
        let spellotron = Catalog::builder(test_cli())
            .with_artifact(artifacts::region::workspace_spellotron())
            .with_artifact(artifacts::region::single_crate_spellotron())
            .build()
            .unwrap();
        let workspace_only = Catalog::builder(test_cli())
            .with_artifact(artifacts::region::workspace_spellotron())
            .build()
            .unwrap();

        assert_eq!(notes(&spellotron, true), 1);
        assert_eq!(notes(&spellotron, false), 1);
        assert_eq!(notes(&workspace_only, false), 0);
        assert_eq!(notes(&empty_catalog(), true), 0);

        let mut unreadable = HostTextCache {
            read: |path| {
                if path.ends_with("spellcheck.toml") {
                    Err(app_err!("unreadable"))
                } else {
                    Ok(None)
                }
            },
            ..memory_hosts()
        };
        let workspace = Workspace {
            members: Vec::new(),
            manifest_relpath: "Cargo.toml".to_owned(),
            has_workspace_table: true,
        };
        let result = build_plan_with_hosts(
            Path::new("memory"),
            &workspace,
            &Manifest::default(),
            &[],
            &spellotron,
            &mut unreadable,
        );
        let _ = result.expect_err("an unreadable spellcheck.toml fails the plan");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn existing_delta_trip_wires_are_preserved_without_duplicate_key() {
        let tmp = empty_workspace();
        fs::write(
            tmp.path().join(".delta.toml"),
            "trip_wire_patterns = [\"custom/**\"]\n\n[git]\nremote_branch = \"origin/release\"\n",
        )
        .unwrap();
        let args = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };

        let outcome = run_update(&Catalog::anvil(), &args, tmp.path()).unwrap();

        let content = fs::read_to_string(tmp.path().join(".delta.toml")).unwrap();
        let document: toml_edit::DocumentMut = content.parse().expect("migrated delta config must remain valid TOML");
        assert_eq!(
            document["trip_wire_patterns"].as_array().unwrap().get(0).unwrap().as_str(),
            Some("custom/**")
        );
        assert_eq!(content.matches("trip_wire_patterns").count(), 1);
        let region = find_region(&content, DELTA_REGION_ID, CommentSyntax::Hash).unwrap().unwrap();
        assert!(region.is_empty(), "existing repository policy should opt out of managed defaults");
        assert!(
            outcome
                .plan
                .notes()
                .iter()
                .any(|note| note.contains("Remove the repository key to adopt")),
            "the persistent opt-out must be visible in the plan summary"
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn legacy_delta_region_moves_to_start_and_settles() {
        let tmp = empty_workspace();
        let header = "# Copyright (c) Microsoft Corporation.\n# Licensed under the MIT License.\n";
        let old_body = "[delta]\nroot-files = [\"Cargo.lock\", \"Cargo.toml\", \"rust-toolchain.toml\"]\n";
        let old_host = format!(
            "{header}\n[git]\nremote_branch = \"origin/main\"\n\n# >>> anvil-managed: {DELTA_REGION_ID}\n\
             {old_body}# <<< anvil-managed: {DELTA_REGION_ID}\n"
        );
        fs::write(tmp.path().join(".delta.toml"), old_host).unwrap();
        let mut manifest = Manifest::default();
        manifest.set_region(".delta.toml", DELTA_REGION_ID, checksum_str(old_body));
        manifest.save(tmp.path()).unwrap();

        let first = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap();

        let content = fs::read_to_string(tmp.path().join(".delta.toml")).unwrap();
        assert!(
            content.starts_with(&format!("{header}\n# >>> anvil-managed: {DELTA_REGION_ID}\n")),
            "the upgraded root-level key must precede every TOML table:\n{content}"
        );
        let document: toml_edit::DocumentMut = content.parse().expect("upgraded delta config must be valid TOML");
        assert!(document["trip_wire_patterns"].is_array());
        assert_eq!(content.matches("trip_wire_patterns").count(), 1);
        assert_eq!(first.plan.notes().len(), 0);

        let saved = Manifest::load(tmp.path()).unwrap();
        let key = crate::manifest::RegionKey {
            host: ".delta.toml".to_owned(),
            id: DELTA_REGION_ID.to_owned(),
        };
        let expected_checksum = checksum_str(
            &crate::workspace::load_workspace(tmp.path())
                .unwrap()
                .render(include_str!("../templates/regions/delta.toml")),
        );
        assert_eq!(saved.regions.get(&key).map(String::as_str), Some(expected_checksum.as_str()));

        let second = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap();
        assert!(
            !second.plan.has_changes(),
            "the relocated Delta region should be idempotent:\n{}",
            second.plan.summary(Some(&second.previous_manifest))
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn malformed_delta_host_is_left_untouched_while_other_artifacts_update() {
        {
            let malformed = "[git\nremote_branch = \"origin/main\"\n".to_owned();
            let tmp = empty_workspace();
            fs::write(tmp.path().join(".delta.toml"), &malformed).unwrap();
            let previous_checksum = checksum_str("previous managed body\n");
            let mut manifest = Manifest::default();
            manifest.set_region(".delta.toml", DELTA_REGION_ID, previous_checksum.clone());
            manifest.save(tmp.path()).unwrap();

            let outcome = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap();

            assert_eq!(fs::read_to_string(tmp.path().join(".delta.toml")).unwrap(), malformed);
            assert!(tmp.path().join("Justfile").is_file(), "unrelated artifacts should still be emitted");
            assert!(
                outcome
                    .plan
                    .refusals()
                    .iter()
                    .any(|refusal| refusal.contains("Refused to manage .delta.toml")),
                "the scoped refusal must be visible to the user"
            );
            assert_eq!(
                outcome.plan.dry_run_exit_code(),
                1,
                "a scoped refusal must fail a dry-run drift gate"
            );
            let delta_item = outcome
                .plan
                .items()
                .iter()
                .find(|item| {
                    matches!(
                        &item.target,
                        Target::Region { host, id } if host == ".delta.toml" && id == DELTA_REGION_ID
                    )
                })
                .expect("Delta region should remain represented in the plan");
            assert_eq!(delta_item.decision, Decision::LeaveAlone);
            assert!(!tmp.path().join(".delta.toml.anvil-proposed").exists());
            let saved = Manifest::load(tmp.path()).unwrap();
            let key = crate::manifest::RegionKey {
                host: ".delta.toml".to_owned(),
                id: DELTA_REGION_ID.to_owned(),
            };
            assert_eq!(
                saved.regions.get(&key),
                Some(&previous_checksum),
                "a scoped refusal must preserve the previous region ownership record"
            );
        }
    }

    /// Files that were previously rendered but are no longer in scope
    /// (e.g., a backend was disabled) must surface as `Remove` plan items
    /// when the on-disk content still matches what we last wrote. This
    /// exercises the `plan_removals` path end-to-end.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn disabling_a_backend_removes_its_orphaned_files() {
        use crate::decision::Decision;

        let tmp = empty_workspace();

        // First: write everything including the github backend.
        let with_gh = Cli {
            backends: vec!["github".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let first = run_update(&Catalog::anvil(), &with_gh, tmp.path()).unwrap();
        assert!(first.applied);
        let github_workflow = tmp.path().join(".github/workflows/anvil-pr.yml");
        assert!(github_workflow.is_file());

        // Second: disable backends. The previously rendered github files
        // should now be queued for removal (file unchanged on disk since
        // last render → Decision::Remove).
        let no_be = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let second = run_update(&Catalog::anvil(), &no_be, tmp.path()).unwrap();

        let removed: Vec<&str> = second
            .plan
            .items()
            .iter()
            .filter(|i| i.decision == Decision::Remove)
            .filter_map(|i| match &i.target {
                crate::plan::Target::File { path } => Some(path.as_str()),
                crate::plan::Target::Region { .. } => None,
            })
            .collect();
        assert!(
            removed.contains(&".github/workflows/anvil-pr.yml"),
            "expected anvil-pr.yml to be queued for removal; got: {removed:?}"
        );
        assert!(
            !github_workflow.exists(),
            "expected the orphaned github workflow file to actually be removed from disk"
        );
    }

    /// User-customized orphans (file no longer in scope, but the on-disk
    /// contents diverge from what we last wrote) must be left alone via
    /// `OrphanedKept`, not deleted.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn customized_orphans_are_kept_not_removed() {
        use crate::decision::Decision;

        let tmp = empty_workspace();
        let with_gh = Cli {
            backends: vec!["github".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &with_gh, tmp.path()).unwrap();

        let github_workflow = tmp.path().join(".github/workflows/anvil-pr.yml");
        fs::write(&github_workflow, "# user edited this\n").unwrap();

        let no_be = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let second = run_update(&Catalog::anvil(), &no_be, tmp.path()).unwrap();

        let kept: Vec<&str> = second
            .plan
            .items()
            .iter()
            .filter(|i| i.decision == Decision::OrphanedKept)
            .filter_map(|i| match &i.target {
                crate::plan::Target::File { path } => Some(path.as_str()),
                crate::plan::Target::Region { .. } => None,
            })
            .collect();
        assert!(
            kept.contains(&".github/workflows/anvil-pr.yml"),
            "expected customized orphan to surface as OrphanedKept; got: {kept:?}"
        );
        assert!(github_workflow.is_file(), "customized orphan must not be deleted from disk");
        assert_eq!(
            fs::read_to_string(&github_workflow).unwrap(),
            "# user edited this\n",
            "customized orphan contents must be preserved"
        );
    }

    /// A previously-tracked owned file that is already missing on disk must
    /// surface as `Remove` (purging the stale manifest entry), not as a
    /// "customized orphan" transfer -- there is no content to keep. The
    /// apply stays a disk no-op because `remove_file` absorbs `NotFound`.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn already_gone_orphan_file_surfaces_as_remove() {
        use crate::decision::Decision;

        let tmp = empty_workspace();
        let with_gh = Cli {
            backends: vec!["github".to_owned()],
            no_backends: false,
            dry_run: false,
            force: false,
        };
        let _ = run_update(&Catalog::anvil(), &with_gh, tmp.path()).unwrap();

        // Delete a tracked owned file so it is "already gone" on the next
        // run while still present in the manifest.
        let github_workflow = tmp.path().join(".github/workflows/anvil-pr.yml");
        fs::remove_file(&github_workflow).unwrap();

        let no_be = Cli {
            backends: vec![],
            no_backends: true,
            dry_run: false,
            force: false,
        };
        let second = run_update(&Catalog::anvil(), &no_be, tmp.path()).unwrap();

        let classify = |decision: Decision| -> Vec<String> {
            second
                .plan
                .items()
                .iter()
                .filter(|i| i.decision == decision)
                .filter_map(|i| match &i.target {
                    crate::plan::Target::File { path } => Some(path.clone()),
                    crate::plan::Target::Region { .. } => None,
                })
                .collect()
        };
        let removed = classify(Decision::Remove);
        let kept = classify(Decision::OrphanedKept);
        assert!(
            removed.iter().any(|p| p == ".github/workflows/anvil-pr.yml"),
            "already-gone orphan must surface as Remove; got removed={removed:?}"
        );
        assert!(
            !kept.iter().any(|p| p == ".github/workflows/anvil-pr.yml"),
            "already-gone orphan must NOT be reported as a customized-orphan transfer; got kept={kept:?}"
        );
    }

    /// Direct unit test of `plan_removals` for a region orphan whose host
    /// file no longer exists: it must surface as `OrphanedKept` (drop the
    /// manifest entry, no disk action).
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn plan_removals_region_orphan_with_missing_host() {
        use crate::decision::Decision;

        let tmp = TempDir::new().unwrap();
        let mut previous = Manifest::default();
        previous.set_region("Justfile", "anvil-r", "sha256:body");
        let mut plan = Plan::default();
        plan_removals(
            tmp.path(),
            &previous,
            &mut plan,
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap();
        let orphans: Vec<(&str, &str)> = plan
            .items()
            .iter()
            .filter(|i| i.decision == Decision::OrphanedKept)
            .filter_map(|i| match &i.target {
                Target::Region { host, id } => Some((host.as_str(), id.as_str())),
                Target::File { .. } => None,
            })
            .collect();
        assert_eq!(orphans, vec![("Justfile", "anvil-r")]);
    }

    #[test]
    fn region_targets_are_not_live_owned_files() {
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(
            Target::Region {
                host: "Justfile".to_owned(),
                id: "anvil-r".to_owned(),
            },
            Decision::InSync,
        ));
        plan.push(PlanItem::noop(
            Target::File {
                path: "owned.txt".to_owned(),
            },
            Decision::InSync,
        ));

        assert_eq!(live_files(&plan), BTreeSet::from(["owned.txt".to_owned()]));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn skipping_a_live_region_host_does_not_stop_later_file_removals() {
        let tmp = TempDir::new().unwrap();
        let mut previous = Manifest::default();
        previous.set_file("Justfile", "sha256:old-host");
        previous.set_file("retired.txt", "sha256:retired");

        let mut plan = Plan::default();
        plan.push(PlanItem::noop(
            Target::Region {
                host: "Justfile".to_owned(),
                id: "anvil-r".to_owned(),
            },
            Decision::InSync,
        ));
        plan_removals(
            tmp.path(),
            &previous,
            &mut plan,
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap();

        assert!(plan.items().iter().any(|item| item.target
            == Target::File {
                path: "retired.txt".to_owned()
            }
            && item.decision == Decision::Remove));
    }

    /// Direct unit test of `plan_removals` for a region orphan whose host
    /// file exists with a customized (checksum-diverged) region body: it
    /// must refuse, preserving the user's edits and tracking checksum.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn plan_removals_region_orphan_customized_is_kept() {
        use crate::decision::Decision;

        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("Justfile"),
            "# >>> anvil-managed: anvil-r\nuser edited body\n# <<< anvil-managed: anvil-r\n",
        );
        let mut previous = Manifest::default();
        // Stored checksum deliberately differs from the on-disk body, so
        // decide_removal classifies the region as a customized orphan.
        previous.set_region("Justfile", "anvil-r", "sha256:stored-different");
        let mut plan = Plan::default();
        plan_removals(
            tmp.path(),
            &previous,
            &mut plan,
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap();
        let orphans: Vec<(&str, &str)> = plan
            .items()
            .iter()
            .filter(|i| i.decision == Decision::LeaveAlone)
            .filter_map(|i| match &i.target {
                Target::Region { host, id } => Some((host.as_str(), id.as_str())),
                Target::File { .. } => None,
            })
            .collect();
        assert_eq!(orphans, vec![("Justfile", "anvil-r")]);
        assert_eq!(plan.refusals().len(), 1);
        assert!(plan.refusals()[0].contains(
            "this retired managed region contains edits. Restore its last generated body, empty it, or remove it to complete retirement"
        ));
        assert_eq!(plan.projected_manifest(&previous).regions, previous.regions);
        // Host file untouched.
        assert!(
            fs::read_to_string(tmp.path().join("Justfile"))
                .unwrap()
                .contains("user edited body"),
            "customized region body must be preserved",
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn plan_removals_propagates_owned_file_read_failures() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("retired.txt")).unwrap();
        let mut previous = Manifest::default();
        previous.set_file("retired.txt", "sha256:body");

        let err = plan_removals(
            tmp.path(),
            &previous,
            &mut Plan::default(),
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap_err();

        assert!(err.to_string().contains("retired.txt"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn plan_removals_propagates_retired_region_read_failures() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("host.txt")).unwrap();
        let mut previous = Manifest::default();
        previous.set_region("host.txt", "retired", "sha256:body");

        let err = plan_removals(
            tmp.path(),
            &previous,
            &mut Plan::default(),
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap_err();

        assert!(err.to_string().contains("host.txt"), "{err}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn case_resolved_live_region_does_not_stop_later_retirements() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("host.txt"),
            "# >>> anvil-managed: live\nbody\n# <<< anvil-managed: live\n",
        );
        let mut previous = Manifest::default();
        previous.set_region("HOST.TXT", "live", checksum_str("body\n"));
        previous.set_region("missing.txt", "retired", "sha256:body");
        let mut plan = Plan::default();
        plan.push(PlanItem::noop(
            Target::Region {
                host: "host.txt".to_owned(),
                id: "live".to_owned(),
            },
            Decision::InSync,
        ));

        plan_removals(
            tmp.path(),
            &previous,
            &mut plan,
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap();

        assert!(plan.items().iter().any(|item| {
            item.target
                == Target::Region {
                    host: "HOST.TXT".to_owned(),
                    id: "live".to_owned(),
                }
                && item.decision == Decision::OrphanedKept
        }));
        assert!(plan.items().iter().any(|item| {
            item.target
                == Target::Region {
                    host: "missing.txt".to_owned(),
                    id: "retired".to_owned(),
                }
                && item.decision == Decision::OrphanedKept
        }));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_missing_retired_host_does_not_stop_later_region_removals() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("present.txt"),
            "# >>> anvil-managed: present\nbody\n# <<< anvil-managed: present\n",
        );
        let mut previous = Manifest::default();
        previous.set_region("missing.txt", "missing", "sha256:body");
        previous.set_region("present.txt", "present", checksum_str("body\n"));
        let mut plan = Plan::default();

        plan_removals(
            tmp.path(),
            &previous,
            &mut plan,
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap();

        assert!(plan.items().iter().any(|item| {
            item.target
                == Target::Region {
                    host: "missing.txt".to_owned(),
                    id: "missing".to_owned(),
                }
                && item.decision == Decision::OrphanedKept
        }));
        assert!(plan.items().iter().any(|item| {
            item.target
                == Target::Region {
                    host: "present.txt".to_owned(),
                    id: "present".to_owned(),
                }
                && item.decision == Decision::Remove
        }));
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_malformed_retired_region_does_not_stop_later_region_removals() {
        let tmp = TempDir::new().unwrap();
        write(&tmp.path().join("a-malformed.txt"), "# >>> anvil-managed: malformed\nbody\n");
        write(
            &tmp.path().join("z-present.txt"),
            "# >>> anvil-managed: present\nbody\n# <<< anvil-managed: present\n",
        );
        let mut previous = Manifest::default();
        previous.set_region("a-malformed.txt", "malformed", checksum_str("body\n"));
        previous.set_region("z-present.txt", "present", checksum_str("body\n"));
        let mut plan = Plan::default();

        plan_removals(
            tmp.path(),
            &previous,
            &mut plan,
            &mut HostTextCache::default(),
            &ComposedHosts::default(),
        )
        .unwrap();

        assert!(
            plan.refusals()
                .iter()
                .any(|refusal| refusal.contains("a-malformed.txt") && refusal.contains("matching pair")),
            "the malformed retirement must be refused: {:?}",
            plan.refusals()
        );
        assert!(plan.items().iter().any(|item| {
            item.target
                == Target::Region {
                    host: "z-present.txt".to_owned(),
                    id: "present".to_owned(),
                }
                && item.decision == Decision::Remove
        }));
    }

    /// A catalog with two managed regions targeting the same host file —
    /// the shape that `deny.toml`'s per-section split uses. Built on the
    /// `anvil` identity so the single-tool guard stays satisfied.
    /// One region on one host, for staging the state a later catalog grows out
    /// of.
    fn one_region_catalog(host: &str, id: &str, body: &str) -> Catalog {
        let id: &'static str = Box::leak(id.to_owned().into_boxed_str());
        Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path(host.to_owned()),
                id: RegionId::new(id),
                body: body.to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap()
    }

    fn two_region_catalog(host: &str, id_a: &str, body_a: &str, id_b: &str, body_b: &str) -> Catalog {
        let region = |id: &'static str, body: &str| {
            Artifact::region(RegionSpec {
                host: HostSelector::Path(host.to_owned()),
                id: RegionId::new(id),
                body: body.to_owned(),
                syntax: CommentSyntax::Hash,
            })
        };
        // Leak the ids so RegionId (which holds &'static str) can borrow
        // them; this is test-only setup.
        let id_a: &'static str = Box::leak(id_a.to_owned().into_boxed_str());
        let id_b: &'static str = Box::leak(id_b.to_owned().into_boxed_str());
        Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(region(id_a, body_a))
            .with_artifact(region(id_b, body_b))
            .build()
            .unwrap()
    }

    /// Two managed regions targeting one not-yet-existing host file must
    /// both land in the composed result — the second write must not
    /// overwrite the first. This is the core bug the in-memory host-text
    /// accumulator fixes.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn two_regions_in_one_host_compose_on_fresh_file() {
        let tmp = empty_workspace();
        let catalog = two_region_catalog("shared.toml", "anvil-sec-a", "a = 1\n", "anvil-sec-b", "b = 2\n");

        let outcome = run_update(&catalog, &local_only(), tmp.path()).unwrap();
        assert!(outcome.applied);

        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        assert!(
            shared.contains("# >>> anvil-managed: anvil-sec-a"),
            "first region present:\n{shared}"
        );
        assert!(shared.contains("a = 1"), "first body present:\n{shared}");
        assert!(
            shared.contains("# >>> anvil-managed: anvil-sec-b"),
            "second region present:\n{shared}"
        );
        assert!(shared.contains("b = 2"), "second body present:\n{shared}");

        // Steady state: both regions are now tracked, so a re-run is a no-op.
        let second = run_update(&catalog, &local_only(), tmp.path()).unwrap();
        assert!(!second.plan.has_changes(), "second run should be idempotent");
    }

    /// Invalid synthetic catalog composition still hits the generic parse backstop.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn two_regions_claiming_one_table_refuse_the_second() {
        let tmp = empty_workspace();
        let catalog = two_region_catalog(
            "shared.toml",
            "anvil-sec-a",
            "[licenses]\nallow = [\"MIT\"]\n",
            "anvil-sec-b",
            "[licenses]\nconfidence-threshold = 0.9\n",
        );

        let outcome = run_update(&catalog, &local_only(), tmp.path()).unwrap();

        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        shared
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|error| panic!("the host must stay readable: {error}\n---\n{shared}\n---"));
        assert_eq!(shared.matches("[licenses]").count(), 1, "no duplicate header:\n{shared}");
        assert!(shared.contains("anvil-sec-a"), "the first claim is honored:\n{shared}");
        assert!(!shared.contains("anvil-sec-b"), "the colliding sibling is not written:\n{shared}");

        let refusal = outcome
            .plan
            .refusals()
            .iter()
            .find(|reason| reason.contains("anvil-sec-b"))
            .unwrap_or_else(|| panic!("the collision is reported; got {:#?}", outcome.plan.refusals()));
        assert!(refusal.contains("[licenses]"), "it names the table: {refusal}");
        assert!(
            refusal.contains("unparsable as TOML"),
            "the generic parser backstop reports the fault: {refusal}"
        );
        assert_eq!(
            outcome.plan.dry_run_exit_code(),
            1,
            "and a catalog defect fails the drift gate rather than passing quietly"
        );
    }

    /// A sibling that is *already on disk* is the harder half of the same
    /// fault, and the claim registry got it exactly backwards. `anvil-sec-b`
    /// exists with `[licenses]`; a later catalog adds `anvil-sec-a` ahead of it
    /// declaring the same table. Whichever region claimed first won, so A wrote
    /// and B was refused — but refusing B leaves B's existing region **in the
    /// file**, and the host ends up carrying two `[licenses]` headers, which is
    /// the very outcome the backstop exists to prevent.
    ///
    /// Judging the host as this pass will leave it inverts that: B is staying,
    /// so A is the one refused, and the file on disk stays readable.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_region_added_ahead_of_an_existing_sibling_does_not_break_the_host() {
        let tmp = empty_workspace();
        let threshold = "[licenses]\nconfidence-threshold = 0.9\n";
        let existing = one_region_catalog("shared.toml", "anvil-sec-b", threshold);
        run_update(&existing, &local_only(), tmp.path()).unwrap();

        let grown = two_region_catalog(
            "shared.toml",
            "anvil-sec-a",
            "[licenses]\nallow = [\"MIT\"]\n",
            "anvil-sec-b",
            threshold,
        );
        let outcome = run_update(&grown, &local_only(), tmp.path()).unwrap();

        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        shared
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|error| panic!("the host must stay readable: {error}\n---\n{shared}\n---"));
        assert_eq!(shared.matches("[licenses]").count(), 1, "no duplicate header:\n{shared}");
        assert!(shared.contains("anvil-sec-b"), "the region already on disk is kept:\n{shared}");
        assert!(
            !shared.contains("anvil-sec-a"),
            "the region that would collide is not written:\n{shared}"
        );

        let refusal = outcome
            .plan
            .refusals()
            .iter()
            .find(|reason| reason.contains("anvil-sec-a"))
            .unwrap_or_else(|| panic!("the collision is reported; got {:#?}", outcome.plan.refusals()));
        assert!(refusal.contains("unparsable as TOML"), "the parser reports the fault: {refusal}");
    }

    /// A dotted assignment declares its table exactly as a header does, so a
    /// region writing `lints.rust.* = ...` and a sibling writing `[lints]`
    /// compose into a file TOML rejects. The claim registry enumerated headers
    /// only, so the dotted side claimed nothing and both regions passed. The
    /// parser has no such blind spot.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_dotted_region_and_a_headed_sibling_do_not_compose_into_a_broken_host() {
        let tmp = empty_workspace();
        let catalog = two_region_catalog(
            "shared.toml",
            "anvil-sec-a",
            "lints.rust.unsafe_code = \"deny\"\n",
            "anvil-sec-b",
            "[lints]\nworkspace = true\n",
        );

        let outcome = run_update(&catalog, &local_only(), tmp.path()).unwrap();

        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        shared
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|error| panic!("the host must stay readable: {error}\n---\n{shared}\n---"));
        assert!(
            outcome.plan.refusals().iter().any(|reason| reason.contains("anvil-sec-b")),
            "the collision is reported; got {:#?}",
            outcome.plan.refusals()
        );
    }

    /// A table moving from one live region to another, in the ordering that
    /// costs a run: the region *gaining* the table is planned first, while the
    /// one giving it up still declares it on disk.
    ///
    /// This is the shape behind the review's swap example, minus the swap. It
    /// is not a deadlock — the giving side writes in the same pass, so the
    /// second run completes the move — and pinning that here is what stops a
    /// later change from turning one wasted run into a permanent refusal. A
    /// catalog that *exchanges* tables never reaches this state and is not
    /// supported; the refusal says so.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn a_table_moving_between_live_regions_settles_on_the_second_run() {
        let tmp = empty_workspace();

        let v1 = two_region_catalog("shared.toml", "anvil-sec-a", "a = 1\n", "anvil-sec-b", "[shared]\nk = 1\n");
        assert!(run_update(&v1, &local_only(), tmp.path()).unwrap().applied);

        // `[shared]` moves to the region planned FIRST, so it is spliced while
        // the region giving it up has not been reached yet.
        let v2 = two_region_catalog("shared.toml", "anvil-sec-a", "[shared]\nk = 1\n", "anvil-sec-b", "b = 2\n");

        let second = run_update(&v2, &local_only(), tmp.path()).unwrap();
        let refusal = second
            .plan
            .refusals()
            .iter()
            .find(|reason| reason.contains("anvil-sec-a"))
            .unwrap_or_else(|| panic!("the move is reported; got {:#?}", second.plan.refusals()));
        assert!(
            refusal.contains("re-run to complete it"),
            "the remedy must say a second run finishes the move: {refusal}"
        );
        assert!(
            !refusal.contains("Reconcile the hand-written table"),
            "nothing hand-written is involved: {refusal}"
        );
        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        shared
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|error| panic!("the host must stay readable: {error}\n---\n{shared}\n---"));

        // The giving side wrote in that same pass, so the move now completes.
        let third = run_update(&v2, &local_only(), tmp.path()).unwrap();
        assert!(
            third.plan.refusals().is_empty(),
            "the second run must not repeat the refusal; got {:#?}",
            third.plan.refusals()
        );
        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        shared
            .parse::<toml_edit::DocumentMut>()
            .unwrap_or_else(|error| panic!("the host must stay readable: {error}\n---\n{shared}\n---"));
        assert_eq!(
            shared.matches("[shared]").count(),
            1,
            "the table moved rather than doubling:\n{shared}"
        );
        assert!(shared.contains("b = 2"), "the giving region kept its remaining body:\n{shared}");

        let fourth = run_update(&v2, &local_only(), tmp.path()).unwrap();
        assert!(!fourth.plan.has_changes(), "the move settles rather than oscillating");
    }

    /// Splitting one region into several on the same host (the `deny.toml`
    /// migration): the old combined region is removed while the new
    /// per-section regions are written, all in one host. The removal must
    /// compose with the writes — not overwrite them.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn splitting_a_region_removes_old_and_keeps_new_in_one_host() {
        let tmp = empty_workspace();

        // First run: a single combined region on shared.toml.
        let combined = Catalog::builder(CliMeta::new("anvil"))
            .with_artifact(Artifact::region(RegionSpec {
                host: HostSelector::Path("shared.toml".to_owned()),
                id: RegionId::new("anvil-combined"),
                body: "a = 1\nb = 2\n".to_owned(),
                syntax: CommentSyntax::Hash,
            }))
            .build()
            .unwrap();
        assert!(run_update(&combined, &local_only(), tmp.path()).unwrap().applied);

        // Second run: the combined region is gone from the catalog,
        // replaced by two per-section regions on the same host.
        let split = two_region_catalog("shared.toml", "anvil-sec-a", "a = 1\n", "anvil-sec-b", "b = 2\n");
        let outcome = run_update(&split, &local_only(), tmp.path()).unwrap();
        assert!(outcome.applied);

        let shared = fs::read_to_string(tmp.path().join("shared.toml")).unwrap();
        assert!(
            !shared.contains("anvil-managed: anvil-combined"),
            "old combined region must be spliced out:\n{shared}"
        );
        assert!(shared.contains("anvil-managed: anvil-sec-a"), "new region a kept:\n{shared}");
        assert!(shared.contains("anvil-managed: anvil-sec-b"), "new region b kept:\n{shared}");
        assert!(
            shared.contains("a = 1") && shared.contains("b = 2"),
            "both new bodies kept:\n{shared}"
        );

        // And the migration settles: a re-run with the split catalog is a no-op.
        let third = run_update(&split, &local_only(), tmp.path()).unwrap();
        assert!(!third.plan.has_changes(), "post-split run should be idempotent");
    }

    /// Refusing an edited region does not prevent a clean sibling's update.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn edited_region_is_refused_while_sibling_updates() {
        let tmp = empty_workspace();
        let host = tmp.path().join("shared.toml");

        // Run 1: seed both regions (anvil-sec-a is ordered before anvil-sec-b).
        let v1 = two_region_catalog("shared.toml", "anvil-sec-a", "a = \"v1\"\n", "anvil-sec-b", "b = \"v1\"\n");
        assert!(run_update(&v1, &local_only(), tmp.path()).unwrap().applied);

        let cur = fs::read_to_string(&host).unwrap();
        let customized = upsert_region(&cur, "anvil-sec-a", "a = \"USER\"\n", CommentSyntax::Hash).unwrap();
        fs::write(&host, &customized).unwrap();

        let original = Manifest::load(tmp.path()).unwrap();
        let v2 = two_region_catalog("shared.toml", "anvil-sec-a", "a = \"v2\"\n", "anvil-sec-b", "b = \"v2\"\n");
        let outcome = run_update(&v2, &local_only(), tmp.path()).unwrap();
        assert_eq!(outcome.plan.refusals().len(), 1);

        // Live host: a keeps the user's content; b is updated to v2.
        let live = fs::read_to_string(&host).unwrap();
        assert!(live.contains("a = \"USER\""), "user's region a preserved live:\n{live}");
        assert!(live.contains("b = \"v2\""), "sibling region b written live:\n{live}");

        live.parse::<toml_edit::DocumentMut>().unwrap();
        assert!(!tmp.path().join("shared.toml.anvil-proposed").exists());
        let key = crate::manifest::RegionKey {
            host: "shared.toml".into(),
            id: "anvil-sec-a".into(),
        };
        assert_eq!(Manifest::load(tmp.path()).unwrap().regions[&key], original.regions[&key]);
        let repeated = run_update(&v2, &local_only(), tmp.path()).unwrap();
        assert_eq!(repeated.plan.refusals().len(), 1);
        assert_eq!(repeated.plan.dry_run_exit_code(), 1);
    }

    /// The generated body under a widowed opener stays inside its marker and
    /// stays anvil's, rather than being handed to the repository as ordinary
    /// text that the next write would duplicate.
    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn unmatched_opener_is_refused_without_unmanaging_its_content() {
        let tmp = empty_workspace();
        let host = format!("# >>> anvil-managed: {}\nmax_width = 120\n", region::RUSTFMT_REGION_ID);
        fs::write(tmp.path().join("rustfmt.toml"), &host).unwrap();

        let outcome = run_update(&Catalog::anvil(), &local_only(), tmp.path()).unwrap();
        assert!(outcome.plan.refusals().iter().any(|reason| reason.contains("rustfmt.toml")));
        assert_eq!(fs::read_to_string(tmp.path().join("rustfmt.toml")).unwrap(), host);
    }
}
