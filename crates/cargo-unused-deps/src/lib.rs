// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! A Cargo subcommand that finds unused dependencies.
#![doc(html_logo_url = "https://media.githubusercontent.com/media/microsoft/ox-tools/refs/heads/main/crates/cargo-unused-deps/logo.png")]
#![doc(
    html_favicon_url = "https://media.githubusercontent.com/media/microsoft/ox-tools/refs/heads/main/crates/cargo-unused-deps/favicon.ico"
)]
//!
//! It answers three questions that usually take two other tools and still leave
//! a gap:
//!
//! - **Catalog.** Which `[workspace.dependencies]` entries does no member
//!   inherit? Entries whose explicit `path` points to a workspace member may
//!   stay in the catalog without a consumer or an allow-list entry.
//! - **Unused.** Which declared dependencies did no compiled unit load?
//! - **Misplaced.** Which `[dependencies]` entries only development units load,
//!   and therefore deserve a review of their normal scope?
//!
//! The last two are answered by rustc itself, through the
//! `unused_crate_dependencies` lint. The checker joins each successful compiler
//! job and its effective externs to Cargo's plan. A shared extern can cover more
//! than one applicable manifest row, but cannot prove those rows are individually
//! needed. The plain build is the only production witness. Doctests are compiled,
//! not run, and ignored or expected-failure snippets do not establish use.
//!
//! # Requirements
//!
//! Package-level checks require nightly Cargo's unit graph and nightly rustdoc's
//! compile-only test support. With no package selector, the catalog check remains
//! manifest-only and runs on stable.
//!
//! # Usage
//!
//! Run every check across a Cargo workspace:
//!
//! ```bash
//! cargo +nightly unused-deps --workspace
//! ```
//!
//! Restrict the compiled evidence the way cargo does, which is what lets an
//! impact-scoped pipeline pass its own package list straight through:
//!
//! ```bash
//! cargo +nightly unused-deps --package my-crate --package other-crate
//! ```
//!
//! Or read the same exact specs from UTF-8 files, one per line:
//!
//! ```bash
//! cargo +nightly unused-deps --package-file required.packages
//! ```
//!
//! `--package-file` is repeatable and combines with `--package`, but neither can
//! be used with `--workspace`. LF and CRLF line endings and one leading UTF-8 BOM
//! are accepted. Empty lines are ignored; whitespace, comments, glob patterns,
//! and command-line tokens are not supported. Nonempty whitespace-only files,
//! missing or unreadable files, invalid UTF-8, and malformed specs fail explicitly.
//! Paths are relative to the current directory, not `--manifest-path`.
//! Empty files add no selectors, leaving the
//! workspace-global catalog check (and `--fix`) active without compiling packages.
//!
//! Run only the workspace-global catalog check by omitting package selection:
//!
//! ```bash
//! cargo unused-deps
//! ```
//!
//! Remove unused catalog entries, preserving workspace-member paths:
//!
//! ```bash
//! cargo +nightly unused-deps --fix
//! ```
//!
//! `--manifest-path` points at an explicit workspace root, defaulting to the
//! `Cargo.toml` in the current directory. A manifest with no `[workspace]` table
//! declares no catalog, so that check passes with a note while the rest still
//! run; `--require-workspace` turns it into an error instead.
//!
//! Package selection scopes the compiled evidence only. The catalog check always
//! reads every member, because "no member inherits this entry" is only true if
//! every member was consulted. With no package specs or `--workspace`, no
//! package is compiled and only that catalog check runs.
//!
//! ## Native evidence
//!
//! A regular source check uses Cargo's resolved compiler configuration. With
//! one explicit Cargo build target, target and host jobs are evaluated separately,
//! even when the target triple equals the host triple.
//! For a matrix, run
//! `--workspace --collect target/native.json --evidence-run <run> --publisher-job <job>`
//! on each required native host with the same pinned toolchain and checked-out
//! inputs. Use an ignored output location so published files do not become inputs.
//! Collection succeeds when it writes an evidence file, even if it observes
//! unused externs.
//!
//! The matrix requires identical actual bytes for Git-inventoried files and
//! `Cargo.lock`, not just equivalent Git text. It checks local source
//! prerequisites and compile-time environment dependencies reported by rustc.
//! Only `CARGO_PKG_NAME` and `CARGO_PKG_VERSION` are allowed, and any reported
//! values must match the owning package in locked Cargo metadata.
//! `CARGO_MANIFEST_DIR` is a checkout-specific absolute path, not a portable
//! input. Matrix collection exits with code 2 without publishing evidence if
//! rustc reports it, including for `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt"))`.
//! Use ordinary checking for such builds. The matrix does not trace runtime
//! environment reads.
//! It does not attest ignored files read only during doctest extraction.
//! Track those files in Git before relying on cross-host reconciliation.
//! Matrix commands pin `split-debuginfo` for the `dev` and `test` profiles and
//! their build overrides to the first mode the leg's rustc target supports:
//! `off`, `packed`, then `unpacked`. This replaces explicit root profile and
//! build-override values, but retains more specific package overrides and all
//! other profile settings. Regular source checks do not apply this pin.
//!
//! For a regular source check, an environment-selected workspace compiler wrapper
//! must invoke the supplied compiler with its arguments unchanged. Unset
//! `RUSTC_WORKSPACE_WRAPPER` or `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER` if it does
//! not forward the compiler, as with `clippy-driver`.
//!
//! On the reconciliation job, pass `--workspace --evidence-run <run>` and, for each
//! required job, one `--reconcile <path>`, `--require-native <triple>`,
//! `--require-job <job>` and `--require-checksum <sha256>` in matching order. Obtain
//! these identities and checksums from the current successful publishers, not from
//! the evidence files. Reconciliation checks the checkout and does not compile.
//! Exit codes are 0 for no selected findings, 1 for findings, and 2 for incomplete
//! or incompatible evidence. Neither matrix mode accepts `--fix`.
//!
//! # Configuration
//!
//! A dependency kept on purpose is exempted in the workspace manifest:
//!
//! ```toml
//! [workspace.metadata.unused-deps]
//! allowed = ["kept-on-purpose"]
//!
//! [package.metadata.unused-deps]
//! allowed = ["package-local-side-effect"]
//! ```
//!
//! A workspace-level `allowed` name declared by neither the catalog nor any
//! member is reported as stale without failing the run. The lists are also the
//! answer for a dependency linked for its side effects and never named -- an
//! allocator or `-sys` shim -- where "unused" is literally true and
//! operationally wrong.
//!
//! # Fixing
//!
//! `--fix` covers the catalog only. It replaces the manifest atomically -- a
//! temporary file in the same directory, renamed over the original, carrying the
//! permissions of the manifest it replaces and following a symlinked manifest to
//! its target. Before replacement it rechecks workspace membership, the paths
//! it plans to remove, and every manifest input. A conflict aborts the write.
//! This narrows but cannot close the final comparison-to-rename race.
//!
//! Comments on a removed entry are carried to the next surviving entry, which
//! keeps a group header attached to the group it introduces. A note about one
//! specific dependency is indistinguishable from such a header, so every move
//! is reported on stderr: check that carried text still describes the entry it
//! landed on. Comments that cannot be placed -- the removal emptied the table,
//! or left a trailing survivor with nothing to append to -- are reported as
//! dropped.
//!
//! Removing a dependency a crate declares is not automated: the evidence is
//! strong enough to fail a build and ask a human, not strong enough to edit code
//! paths nobody compiled.
//!
//! # Installation
//!
//! ```bash
//! cargo install cargo-unused-deps
//! ```
//!
//! # Example output
//!
//! ```text
//! ✅ All 70 workspace dependencies in Cargo.toml are inherited by one of 10 members.
//! ❌ Found 1 dependency problem:
//!
//!   my-crate [dependencies] once_cell: no compiled unit loaded it.
//!       remove it from [dependencies], or preserve that scope while narrowing where it is declared.
//! ```

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod attest;
mod audit;
mod detect;
mod doctests;
mod edges;
mod evidence;
mod fix;
mod plan;
mod verdict;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cargo_metadata::MetadataCommand;
use clap::builder::Styles;
use clap::builder::styling::{AnsiColor, Effects};
use clap::{Parser, Subcommand};
use ohno::{AppError, IntoAppError};
use tempfile::NamedTempFile;

use crate::detect::{Catalog, ManifestInput, Section, WorkspaceCatalog};
use crate::fix::Carry;

type Result<T> = std::result::Result<T, AppError>;

// Deliberately identical to the palette of the repository's other styled Cargo
// subcommands, so help output looks the same whichever one the user reaches for.
const CLAP_STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default());

/// Cargo subcommand to find unused and misplaced dependencies.
#[derive(Parser, Debug)]
#[command(bin_name = "cargo", version, about, author)]
#[command(styles = CLAP_STYLES)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// The subcommand token Cargo passes through, and the options that follow it.
///
/// Cargo invokes a custom subcommand as `cargo-unused-deps unused-deps ...`, so
/// the tool parses the repeated name as a nested subcommand and takes the check's
/// options from that level rather than from the top-level parser.
#[derive(Subcommand, Debug)]
enum Commands {
    /// Find unused catalog entries and unused or misplaced package dependencies
    #[command(version, display_name = "cargo-unused-deps")]
    UnusedDeps {
        /// Path to the workspace root Cargo.toml
        #[arg(long, default_value = "Cargo.toml", value_name = "PATH")]
        manifest_path: PathBuf,

        /// Exact package selector to gather compile evidence for. Repeatable
        #[arg(short = 'p', long = "package", value_name = "SPEC")]
        packages: Vec<String>,

        /// Read exact package specs from a UTF-8 file, one per line. Repeatable
        #[arg(long = "package-file", value_name = "PATH")]
        package_files: Vec<PathBuf>,

        /// Gather compile evidence for every workspace member
        #[arg(long, conflicts_with_all = ["packages", "package_files"])]
        workspace: bool,

        /// Exclude a member from a --workspace run. Repeatable
        #[arg(long, value_name = "SPEC", requires = "workspace")]
        exclude: Vec<String>,

        /// Run only the named checks
        #[arg(long = "check", value_name = "NAME", value_enum)]
        checks: Vec<Check>,

        /// Remove unused catalog entries, preserving paths to workspace members
        #[arg(long)]
        fix: bool,

        /// Treat a manifest with no [workspace] table as an error
        #[arg(long)]
        require_workspace: bool,

        /// Write one native evidence file, without judging it
        ///
        /// The matrix fingerprints the actual bytes of Git-inventoried files and Cargo.lock.
        /// It checks rustc source prerequisites and accepts only compile-time environment dependencies tied to locked Cargo package metadata.
        /// It does not attest ignored files read only during doctest extraction. Track those files in Git before relying on cross-host reconciliation.
        #[arg(long, requires_all = ["workspace", "evidence_run", "publisher_job"], conflicts_with_all = ["fix", "reconcile"])]
        collect: Option<PathBuf>,

        /// Read one evidence file from a required native publisher
        #[arg(long, requires_all = ["workspace", "evidence_run", "require_native", "require_job", "require_checksum"], conflicts_with = "fix")]
        reconcile: Vec<PathBuf>,

        /// Trusted native triple for the evidence file in the corresponding position
        #[arg(long, requires = "reconcile")]
        require_native: Vec<String>,

        /// Current run or local experiment identity
        #[arg(long)]
        evidence_run: Option<String>,

        /// Identity of the successful native publisher job
        #[arg(long, requires = "collect")]
        publisher_job: Option<String>,

        /// Trusted publisher job identity for the corresponding evidence file
        #[arg(long, requires = "reconcile")]
        require_job: Vec<String>,

        /// Trusted publisher SHA-256 for the corresponding evidence file
        #[arg(long, requires = "reconcile")]
        require_checksum: Vec<String>,
    },
}

/// The checks a run can perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Check {
    /// Declared dependencies no unit loaded.
    Unused,

    /// Normal dependencies only development units use.
    Misplaced,
}

impl Check {
    /// Whether `selected` asks for this check. An empty selection means all.
    fn wanted(self, selected: &[Self]) -> bool {
        selected.is_empty() || selected.contains(&self)
    }
}

/// Entry point: either the check, or the compiler shim rustdoc invokes.
///
/// rustdoc calls a `--test-builder` as a bare rustc, with no flag of ours to
/// key on, so shim mode is signaled by the capture-file variable this tool
/// sets on the doctest build it starts.
///
/// # Errors
///
/// Returns whatever the selected mode returns.
//
// The shim branch runs in rustdoc's child process. Its behavior is covered by
// the doctest integration cases, but that child does not contribute a profile
// to the parent coverage run.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn dispatch(args: &[OsString]) -> std::result::Result<ExitCode, AppError> {
    dispatch_with(
        args,
        |key| std::env::var_os(key),
        evidence::wrapper,
        doctests::rustdoc_wrapper,
        doctests::shim,
        || run(Cli::parse()),
    )
}

fn dispatch_with(
    args: &[OsString],
    environment: impl Fn(&str) -> Option<OsString>,
    wrapper: impl FnOnce(&[OsString]) -> Result<ExitCode>,
    rustdoc: impl FnOnce(&[OsString]) -> Result<ExitCode>,
    shim: impl FnOnce(&[OsString], &Path) -> Result<ExitCode>,
    run: impl FnOnce() -> Result<ExitCode>,
) -> Result<ExitCode> {
    if environment(doctests::RUSTDOC_WRAPPER_VAR).is_some() && args.iter().any(|arg| arg == "--test-run-directory") {
        return rustdoc(&args[1..]);
    }
    if environment(evidence::WRAPPER_VAR).is_some() {
        return wrapper(&args[1..]);
    }
    if environment(doctests::RUSTDOC_WRAPPER_VAR).is_some() {
        return rustdoc(&args[1..]);
    }
    if let Some(capture) = environment(doctests::CAPTURE_VAR) {
        let subcommand = args.get(1).map(OsString::as_os_str);
        if subcommand != Some(SUBCOMMAND.as_ref()) {
            return shim(&args[1..], Path::new(&capture));
        }
    }

    run()
}

/// The cargo subcommand this binary answers to.
const SUBCOMMAND: &str = "unused-deps";

/// Execute the requested Cargo subcommand checks.
///
/// Returns [`ExitCode::SUCCESS`] when every catalog entry is inherited, points to
/// a workspace member, or is allowed and the selected checks find no unused or misplaced
/// declarations. Under `--fix`, successfully removing uninherited catalog
/// entries satisfies the catalog half. Returns [`ExitCode::FAILURE`] for any
/// remaining finding. Returning an exit code (rather than calling
/// `std::process::exit`) lets `main` unwind normally so the process terminates
/// through the standard runtime path -- important under coverage
/// instrumentation, where an abrupt exit can skip the profile flush.
///
/// # Errors
///
/// Returns an error if a manifest cannot be read or parsed, workspace members
/// cannot be enumerated, compiler or doctest evidence collection fails, package
/// selectors are invalid, or a fixed manifest cannot be written back.
fn run(cli: Cli) -> Result<ExitCode> {
    let Commands::UnusedDeps {
        manifest_path,
        workspace,
        exclude,
        checks,
        require_workspace,
        collect,
        reconcile,
        require_native,
        evidence_run,
        publisher_job,
        require_job,
        require_checksum,
        ..
    } = &cli.command;
    if collect.is_some() || !reconcile.is_empty() || evidence_run.is_some() {
        let result = (|| {
            let mode = if let Some(path) = collect {
                audit::Mode::Collect(path.clone(), publisher_job.clone().unwrap_or_default())
            } else if !reconcile.is_empty() {
                audit::Mode::Reconcile(
                    reconcile.clone(),
                    require_native.clone(),
                    require_job.clone(),
                    require_checksum.clone(),
                )
            } else {
                ohno::bail!("--evidence-run requires --collect or --reconcile");
            };
            let manifest = workspace_manifest_of(manifest_path)?;
            let selection = PackageSelection {
                packages: Vec::new(),
                workspace: *workspace,
                exclude: exclude.clone(),
            };
            let workspace = workspace_of(&manifest)?;
            let selected = selection.resolve(&workspace.packages)?;
            let flags = selection.flags(&workspace.packages, &selected);
            audit::run(
                &plan::Recipe {
                    manifest: &manifest,
                    selectors: &flags,
                    locked: true,
                    split_debuginfo: None,
                },
                &audit::Context {
                    workspace: &workspace,
                    selected_paths: &selected,
                    selection: &selection,
                    checks,
                    require_workspace: *require_workspace,
                    run: evidence_run.as_deref().unwrap_or_default(),
                },
                mode,
            )
        })();
        return Ok(match result {
            Ok(false) => ExitCode::SUCCESS,
            Ok(true) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("Dependency audit incomplete: {error}");
                ExitCode::from(2)
            }
        });
    }
    run_with(
        cli,
        |path| fs::read(path),
        workspace_manifest_of,
        workspace_of,
        catalog_check,
        source_checks,
    )
}

fn run_with(
    cli: Cli,
    read_package_file: impl FnMut(&Path) -> std::io::Result<Vec<u8>>,
    resolve_manifest: impl FnOnce(&Path) -> Result<PathBuf>,
    load_workspace: impl FnOnce(&Path) -> Result<Workspace>,
    check_catalog: impl FnOnce(&Path, bool, bool) -> Result<ExitCode>,
    check_sources: impl FnOnce(&Path, &[OsString], &Workspace, &BTreeSet<PathBuf>, &[Check]) -> Result<bool>,
) -> Result<ExitCode> {
    let Commands::UnusedDeps {
        manifest_path,
        packages,
        package_files,
        workspace,
        exclude,
        checks,
        fix,
        require_workspace,
        ..
    } = cli.command;
    let packages = package_specs(packages, &package_files, read_package_file)?;
    let manifest_path = resolve_manifest(&manifest_path)?;

    let package_context = if package_checks_selected(&packages, workspace) {
        let selection = PackageSelection {
            packages,
            workspace,
            exclude,
        };
        let workspace = load_workspace(&manifest_path)?;
        let selected = selection.resolve(&workspace.packages)?;
        let flags = selection.flags(&workspace.packages, &selected);
        Some((flags, workspace, selected))
    } else {
        None
    };

    // The catalog question is workspace-global and always runs. Package
    // selection applies only to checks backed by compile evidence.
    let mut failed = check_catalog(&manifest_path, fix, require_workspace)? != ExitCode::SUCCESS;

    if let Some((selection_flags, workspace, selected)) = package_context {
        failed |= check_sources(&manifest_path, &selection_flags, &workspace, &selected, &checks)?;
    }

    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// Whether the caller requested compiler-backed package checks.
fn package_checks_selected(packages: &[String], workspace: bool) -> bool {
    !packages.is_empty() || workspace
}

fn package_specs(
    mut packages: Vec<String>,
    package_files: &[PathBuf],
    mut read: impl FnMut(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<Vec<String>> {
    for path in package_files {
        let bytes = read(path).into_app_err(format!(
            "failed to read package file {}; supply a readable UTF-8 file with one package spec per line",
            path.display()
        ))?;
        let contents = String::from_utf8(bytes).into_app_err(format!(
            "package file {} is not valid UTF-8; save it as UTF-8 with one package spec per line",
            path.display()
        ))?;
        let contents = contents.strip_prefix('\u{feff}').unwrap_or(&contents);
        let initial_count = packages.len();
        for (index, line) in contents.lines().enumerate() {
            if line.is_empty() {
                continue;
            }
            let (name, version) = line.split_once('@').map_or((line, None), |(name, version)| (name, Some(version)));
            if name.is_empty()
                || name.starts_with('-')
                || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                || line.chars().any(char::is_whitespace)
                || version.is_some_and(|version| version.is_empty() || version.contains('@'))
            {
                ohno::bail!(
                    "invalid package spec in {} at line {}: {line:?}; expected an exact package name or name@version, without whitespace, comments, glob patterns, or command-line tokens",
                    path.display(),
                    index + 1
                );
            }
            packages.push(line.to_owned());
        }
        if !contents.is_empty() && packages.len() == initial_count {
            ohno::bail!(
                "package file {} contains whitespace but no package specs; use an empty file for catalog-only checks or supply one exact package spec per line",
                path.display()
            );
        }
    }
    Ok(packages)
}

/// Resolve any member manifest to the root manifest Cargo associates with it.
fn workspace_manifest_of(manifest_path: &Path) -> Result<PathBuf> {
    workspace_manifest_with(manifest_path, members_of)
}

fn workspace_manifest_with(manifest_path: &Path, members: impl FnMut(&Path) -> Result<Vec<PathBuf>>) -> Result<PathBuf> {
    workspace_manifest_resolved_with(manifest_path, members, Path::canonicalize, detect::read_manifest, Path::is_file)
}

fn workspace_manifest_resolved_with(
    manifest_path: &Path,
    mut members: impl FnMut(&Path) -> Result<Vec<PathBuf>>,
    canonicalize: impl FnOnce(&Path) -> std::io::Result<PathBuf>,
    mut read_manifest: impl FnMut(&Path) -> Result<toml_edit::DocumentMut>,
    mut is_file: impl FnMut(&Path) -> bool,
) -> Result<PathBuf> {
    let manifest = read_manifest(manifest_path)?;
    let supplied = canonical_manifest(manifest_path, canonicalize(manifest_path))?;
    if matches!(detect::catalog(&manifest)?, Catalog::Workspace(_)) {
        // Use the same root for Cargo membership, relative catalog paths and
        // edits. If the backing file isn't named Cargo.toml, only the link
        // names a manifest Cargo can open.
        return Ok(if supplied.ends_with("Cargo.toml") {
            supplied
        } else {
            manifest_path.to_path_buf()
        });
    }

    let package_dir = supplied
        .parent()
        .expect("a canonical manifest file path always has a parent directory");

    for ancestor in package_dir.ancestors().skip(1) {
        let candidate = ancestor.join("Cargo.toml");
        if !is_file(&candidate) {
            continue;
        }
        let document = read_manifest(&candidate)?;
        if !matches!(detect::catalog(&document)?, Catalog::Workspace(_)) {
            continue;
        }
        if members(&candidate)?.iter().any(|member| member == &supplied) {
            return Ok(candidate);
        }
    }

    Ok(manifest_path.to_path_buf())
}

fn canonical_manifest(manifest_path: &Path, canonical: std::io::Result<PathBuf>) -> Result<PathBuf> {
    let canonical = canonical.into_app_err(format!("failed to resolve {}", manifest_path.display()))?;
    Ok(canonical)
}

/// Cargo-style package selection for compiler-backed checks.
struct PackageSelection {
    /// Explicit package names or exact `name@version` specs.
    packages: Vec<String>,
    /// Whether every workspace package is selected.
    workspace: bool,
    /// Packages removed from a workspace selection.
    exclude: Vec<String>,
}

impl PackageSelection {
    /// Flags forwarded to Cargo after the same selectors are resolved locally.
    fn flags(&self, packages: &[verdict::Package], selected: &BTreeSet<PathBuf>) -> Vec<OsString> {
        let mut flags = Vec::new();
        if self.workspace {
            flags.push(OsString::from("--workspace"));
        } else {
            for package in packages {
                if selected.contains(&package.manifest_path) {
                    flags.push(OsString::from("--package"));
                    flags.push(OsString::from(package.cargo_spec()));
                }
            }
        }
        for excluded in &self.exclude {
            flags.push(OsString::from("--exclude"));
            flags.push(OsString::from(excluded));
        }
        flags
    }

    /// Resolve the explicitly selected roots against workspace metadata.
    fn resolve(&self, packages: &[verdict::Package]) -> Result<BTreeSet<PathBuf>> {
        let mut selected = if self.workspace {
            packages.iter().map(|package| package.manifest_path.clone()).collect()
        } else {
            resolve_selectors(packages, &self.packages, false)?
        };

        for excluded in resolve_selectors(packages, &self.exclude, true)? {
            selected.remove(&excluded);
        }

        Ok(selected)
    }
}

/// Resolve exact package names and `name@version` specs.
fn resolve_selectors(packages: &[verdict::Package], selectors: &[String], allow_missing: bool) -> Result<BTreeSet<PathBuf>> {
    let mut resolved = BTreeSet::new();
    for selector in selectors {
        if let Some(package) = resolve_selector(packages, selector, allow_missing)? {
            resolved.insert(package.manifest_path.clone());
        }
    }
    Ok(resolved)
}

/// Resolve one exact package name or `name@version` selector.
fn resolve_selector<'a>(packages: &'a [verdict::Package], selector: &str, allow_missing: bool) -> Result<Option<&'a verdict::Package>> {
    let matches: Vec<&verdict::Package> = packages
        .iter()
        .filter(|package| selector == package.name || selector == format!("{}@{}", package.name, package.version))
        .collect();

    match matches.as_slice() {
        [] if allow_missing => Ok(None),
        [] => ohno::bail!("package selector `{selector}` did not match any workspace member"),
        [package] => Ok(Some(*package)),
        _ => ohno::bail!("package selector `{selector}` matched more than one workspace member; qualify it with @version"),
    }
}

/// The checks that read compile evidence: unused declarations and misplaced ones.
///
/// Returns whether anything was found.
fn source_checks(
    manifest_path: &Path,
    selection_flags: &[OsString],
    workspace: &Workspace,
    selected: &BTreeSet<PathBuf>,
    checks: &[Check],
) -> Result<bool> {
    audit::run_native(manifest_path, selection_flags, workspace, selected, checks)
}

/// Render an unconditional or target-specific dependency table.
fn dependency_table(target: Option<&str>, section: &str) -> String {
    target.map_or_else(|| format!("[{section}]"), |target| format!("[target.'{target}'.{section}]"))
}

fn dependency_section(section: Section) -> &'static str {
    match section {
        Section::Normal => "dependencies",
        Section::Development => "dev-dependencies",
        Section::Build => "build-dependencies",
    }
}

/// Split from [`run`] so tests can drive it without a process boundary or a
/// parsed command line.
fn catalog_check(manifest_path: &Path, fix: bool, require_workspace: bool) -> Result<ExitCode> {
    catalog_check_with_hook(manifest_path, fix, require_workspace, |_| {})
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CheckStage {
    MembersEnumerated,
    InheritanceCollected,
    MembersVerified,
}

fn catalog_check_with_hook(manifest_path: &Path, fix: bool, require_workspace: bool, mut hook: impl FnMut(CheckStage)) -> Result<ExitCode> {
    let original = detect::read_manifest_text(manifest_path)?;
    let mut manifest = detect::parse_manifest(&original, manifest_path)?;

    let catalog = match detect::catalog(&manifest)? {
        Catalog::Workspace(catalog) => catalog,
        Catalog::NotAWorkspace => {
            if require_workspace {
                eprintln!("❌ {} has no [workspace] table.", manifest_path.display());
                return Ok(ExitCode::FAILURE);
            }

            eprintln!(
                "ℹ️ {} has no [workspace] table; there is no dependency catalog to check.",
                manifest_path.display()
            );
            return Ok(ExitCode::SUCCESS);
        }
    };

    if catalog.declared.is_empty() && catalog.allowed.is_empty() {
        println!("✅ {} declares no workspace dependencies.", manifest_path.display());
        return Ok(ExitCode::SUCCESS);
    }

    let members = members_of(manifest_path)?;
    hook(CheckStage::MembersEnumerated);
    let inheritance = detect::inherited(&members)?;
    hook(CheckStage::InheritanceCollected);
    let root = manifest_path.parent().expect("the workspace manifest was read from a file path");
    let verify_members = fix.then_some(|| {
        verify_members_unchanged(&members, members_of(manifest_path))?;
        hook(CheckStage::MembersVerified);
        Ok(())
    });
    let (unused, stale) = detect::partition(&catalog, &inheritance, root, verify_members, Path::canonicalize)?;

    // #[gamma::skip(call_result.default, reason = "report_stale returns unit; diagnostics still execute and () is replaced with ()")]
    report_stale(&stale);

    if catalog.declared.is_empty() {
        println!("✅ {} declares no workspace dependencies.", manifest_path.display());
        return Ok(ExitCode::SUCCESS);
    }

    if unused.is_empty() {
        let member_count = members.len();
        // #[gamma::skip(call_result.default, reason = "report_clean returns unit; diagnostics still execute and () is replaced with ()")]
        report_clean(manifest_path, &catalog, &inheritance.keys, member_count);
        return Ok(ExitCode::SUCCESS);
    }

    if !fix {
        // #[gamma::skip(call_result.default, reason = "report_unused returns unit; diagnostics still execute and () is replaced with ()")]
        report_unused(manifest_path, &unused);
        return Ok(ExitCode::FAILURE);
    }

    let outcome = fix::remove(&mut manifest, &unused);
    write_back(manifest_path, &original, &inheritance.inputs, &manifest.to_string())?;

    println!(
        "🧹 Removed {} unused workspace {} from {}.",
        outcome.removed,
        entries(outcome.removed),
        manifest_path.display()
    );
    // #[gamma::skip(call_result.default, reason = "report_carries returns unit; diagnostics still execute and () is replaced with ()")]
    report_carries(&outcome.carries);

    Ok(ExitCode::SUCCESS)
}

/// Replace `manifest_path` with `contents`.
///
/// The replacement is atomic, and happens only if every manifest input still
/// holds what detection read.
///
/// The workspace root manifest is the one file whose loss breaks every other
/// tool in the repository, so it is never truncated in place: the replacement
/// is written to a temporary file in the same directory and renamed over the
/// original, which is atomic on one filesystem. `cargo metadata` and member
/// scanning run between the reads and the write, so that window is wide enough
/// for an editor to save into either the root or a member manifest -- hence the
/// unchanged-input guards.
///
/// Replacing a file by rename brings the temporary file's identity with it, so
/// two properties an in-place write would have kept are restored deliberately:
///
/// - **Permissions.** A temporary file is created owner-only, and a rename
///   carries its mode rather than inheriting the target's, so the manifest's
///   own permissions are read first and applied to the replacement. Without
///   that, a world-readable manifest silently comes back owner-only, which git
///   does not track and the next differently-owned reader discovers the hard
///   way.
/// - **Symlinks.** A symlinked manifest is resolved first, so the rename lands
///   on the file the link points at and the indirection survives. Replacing the
///   link itself would quietly turn it into a regular file.
fn write_back(manifest_path: &Path, original: &str, member_inputs: &[ManifestInput], contents: &str) -> Result<()> {
    write_back_with_fault(manifest_path, original, member_inputs, contents, None)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WriteBackStep {
    Resolve,
    Read,
    Metadata,
    Create,
    Write,
    Permissions,
    Persist,
}

fn faultable<T>(step: WriteBackStep, fault: Option<WriteBackStep>, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    if fault == Some(step) {
        ohno::bail!("injected {step:?} failure");
    }

    operation()
}

fn write_back_with_fault(
    manifest_path: &Path,
    original: &str,
    member_inputs: &[ManifestInput],
    contents: &str,
    fault: Option<WriteBackStep>,
) -> Result<()> {
    // Eagerly formatted rather than built in `with_context` closures: those
    // closures only run on failures no test can force portably.
    let resolve_failure = format!("failed to resolve {}", manifest_path.display());
    let read_failure = format!("failed to re-read {} before writing it", manifest_path.display());
    let metadata_failure = format!("failed to read the permissions of {}", manifest_path.display());
    let write_failure = format!("failed to write {}", manifest_path.display());
    let permissions_failure = format!("failed to apply the permissions of {} to its replacement", manifest_path.display());
    let persist_failure = format!("failed to replace {}", manifest_path.display());

    // Follow a symlinked manifest through to its target, the way an in-place
    // write would have.
    let target = faultable(WriteBackStep::Resolve, fault, || {
        fs::canonicalize(manifest_path).into_app_err(resolve_failure)
    })?;

    let current = faultable(WriteBackStep::Read, fault, || {
        fs::read_to_string(&target).into_app_err(read_failure)
    })?;
    if current != original {
        ohno::bail!(
            "{} changed on disk while the check was running; not writing",
            manifest_path.display()
        );
    }

    for input in member_inputs {
        let current = fs::read_to_string(&input.path).into_app_err(format!("failed to re-read {} before writing", input.path.display()))?;
        if current != input.contents {
            ohno::bail!("{} changed on disk while the check was running; not writing", input.path.display());
        }
    }

    let permissions = faultable(WriteBackStep::Metadata, fault, || {
        fs::metadata(&target).into_app_err(metadata_failure)
    })?
    .permissions();
    let directory = target
        .parent()
        .expect("a canonicalized file path always names a file, so it always has a parent directory");

    // Same directory as the manifest, so the rename stays on one filesystem.
    let mut staged = faultable(WriteBackStep::Create, fault, || {
        NamedTempFile::new_in(directory).into_app_err(write_failure.clone())
    })?;
    faultable(WriteBackStep::Write, fault, || {
        staged.write_all(contents.as_bytes()).into_app_err(write_failure)
    })?;
    faultable(WriteBackStep::Permissions, fault, || {
        staged.as_file().set_permissions(permissions).into_app_err(permissions_failure)
    })?;
    faultable(WriteBackStep::Persist, fault, || {
        staged.persist(&target).map(|_| ()).into_app_err(persist_failure)
    })?;

    Ok(())
}

/// Manifest paths of every workspace member, as Cargo resolves them.
///
/// Deferring to `cargo metadata` rather than re-deriving `members`, its globs
/// and `exclude` keeps this in step with Cargo itself; a member missed here
/// would look like an entry nobody inherits.
fn members_of(manifest_path: &Path) -> Result<Vec<PathBuf>> {
    let metadata = MetadataCommand::new()
        .manifest_path(dunce::simplified(manifest_path))
        .no_deps()
        .exec()
        .into_app_err(format!("failed to enumerate the workspace members of {}", manifest_path.display()))?;

    metadata
        .workspace_packages()
        .into_iter()
        .map(|package| {
            let path = package.manifest_path.as_std_path();
            canonical_manifest(path, path.canonicalize())
        })
        .collect()
}

/// Refuse a fix unless the fresh membership snapshot contains the same manifests.
fn verify_members_unchanged(expected: &[PathBuf], current: Result<Vec<PathBuf>>) -> Result<()> {
    let current = current?;
    let expected: BTreeSet<&Path> = expected.iter().map(PathBuf::as_path).collect();
    let current: BTreeSet<&Path> = current.iter().map(PathBuf::as_path).collect();

    if current != expected {
        ohno::bail!("workspace membership changed while the check was running; not writing");
    }

    Ok(())
}

/// Report workspace allow-list entries declared nowhere.
fn report_stale(stale: &[String]) {
    for name in stale {
        eprintln!("⚠️ '{name}' is allowed but is not declared by the workspace or any member; the allow-list entry can be removed.");
    }
}

/// The workspace as the source-level checks need it.
struct Workspace {
    /// Every member, with what it declares.
    packages: Vec<verdict::Package>,

    /// Names exempted workspace-wide.
    allowed: BTreeSet<String>,

    /// Where the evidence build writes, kept apart from the shared cache
    /// because the lint flag changes the build fingerprint.
    evidence_target_dir: tempfile::TempDir,
}

/// Read every member's declarations, the workspace allow-list, and where to build.
fn workspace_of(manifest_path: &Path) -> Result<Workspace> {
    workspace_of_with(manifest_path, || {
        MetadataCommand::new()
            .manifest_path(dunce::simplified(manifest_path))
            .no_deps()
            .exec()
    })
}

fn workspace_of_with(
    manifest_path: &Path,
    execute: impl FnOnce() -> std::result::Result<cargo_metadata::Metadata, cargo_metadata::Error>,
) -> Result<Workspace> {
    let metadata = execute().into_app_err(format!("failed to enumerate the workspace members of {}", manifest_path.display()))?;

    workspace_from(manifest_path, metadata, create_evidence_directory)
}

fn create_evidence_directory(root: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix("run-").tempdir_in(root)
}

fn workspace_from(
    manifest_path: &Path,
    metadata: cargo_metadata::Metadata,
    create_directory: impl FnOnce(&Path) -> std::io::Result<tempfile::TempDir>,
) -> Result<Workspace> {
    let mut packages = Vec::new();
    for package in metadata.workspace_packages() {
        let path = package.manifest_path.clone().into_std_path_buf();
        let document = detect::read_manifest(&path)?;

        packages.push(verdict::Package {
            name: package.name.to_string(),
            version: package.version.to_string(),
            declared: detect::declared_dependencies(&document),
            allowed: detect::package_allowed(&document)?,
            manifest_path: path,
        });
    }

    let root = detect::read_manifest(manifest_path)?;
    let allowed = match detect::catalog(&root)? {
        Catalog::Workspace(catalog) => catalog.allowed,
        Catalog::NotAWorkspace => BTreeSet::new(),
    };

    let evidence_root = metadata.target_directory.into_std_path_buf().join("unused-deps");
    fs::create_dir_all(&evidence_root).into_app_err(format!("failed to create {}", evidence_root.display()))?;
    let evidence_target_dir = create_directory(&evidence_root)
        .into_app_err(format!("failed to create an evidence directory under {}", evidence_root.display()))?;

    Ok(Workspace {
        packages,
        allowed,
        evidence_target_dir,
    })
}

/// Report comments that moved off a removed entry.
///
/// A group header and a note about one specific dependency have identical
/// decor, so carrying the note onto the next entry makes it read as if it were
/// about that one. Naming what moved and where puts the reviewer of the `--fix`
/// diff on the right lines.
fn report_carries(carries: &[Carry]) {
    for carry in carries {
        let sources = carry.from.join("', '");
        match carry.onto.as_ref() {
            Some(onto) => eprintln!(
                "⚠️ Carried {} comment {} from '{sources}' onto '{onto}'; check that the text still describes '{onto}'.",
                carry.lines,
                lines(carry.lines.get())
            ),
            None => eprintln!(
                "⚠️ Dropped {} comment {} from '{sources}': no surviving entry could carry the comments.",
                carry.lines,
                lines(carry.lines.get())
            ),
        }
    }
}

/// Report a catalog with no unused entries.
fn report_clean(manifest_path: &Path, catalog: &WorkspaceCatalog<'_>, inherited: &BTreeSet<String>, members: usize) {
    let declared = catalog.declared.len();
    let covered = catalog.declared.iter().filter(|(key, _)| inherited.contains(*key)).count();

    let qualifier = if declared == covered {
        ""
    } else {
        ", points to a workspace member, or is explicitly allowed"
    };

    println!(
        "✅ {}: every workspace dependency is inherited by a workspace member{qualifier} (declared: {declared}, members: {members}).",
        manifest_path.display()
    );
}

/// Report the entries no member inherits.
fn report_unused(manifest_path: &Path, unused: &[String]) {
    eprintln!(
        "❌ Found {} unused workspace {} in {}:\n",
        unused.len(),
        entries(unused.len()),
        manifest_path.display()
    );
    for name in unused {
        eprintln!("  - {name}");
    }
    eprintln!("\nRe-run with --fix to remove what is listed above.");
}

/// Pluralize `dependency` for `count`.
fn entries(count: usize) -> &'static str {
    if count == 1 { "dependency" } else { "dependencies" }
}

/// Pluralize `line` for `count`.
fn lines(count: usize) -> &'static str {
    if count == 1 { "line" } else { "lines" }
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod source_campaign_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod selection_tests;

#[cfg(test)]
// Miri runs with filesystem isolation, and these tests need real files in a
// real temp directory.
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
