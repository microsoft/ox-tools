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
#[cfg(test)]
use crate::verdict::Verdict;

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

#[cfg(test)]
fn source_checks_with(
    manifest_path: &Path,
    selection_flags: &[OsString],
    workspace: &Workspace,
    selected: &BTreeSet<PathBuf>,
    checks: &[Check],
    mut gather: impl FnMut(&Path, &[OsString], &Path, bool) -> Result<evidence::Evidence>,
    gather_doctests: impl FnOnce(&Path, &Workspace, &[verdict::Finding]) -> Result<doctests::DoctestEvidence>,
) -> Result<bool> {
    let plain_target_dir = workspace.evidence_target_dir.path().join("plain");
    let all_target_dir = workspace.evidence_target_dir.path().join("all-targets");
    // Keep production evidence from default targets separate from the pass
    // that also compiles development units.
    let plain = gather(manifest_path, selection_flags, &plain_target_dir, false)?;
    let all = gather(manifest_path, selection_flags, &all_target_dir, true)?;

    // Doctest evidence can only ever spare a dependency, never accuse one, so
    // it is gathered lazily: judge first without it, then compile the doctests
    // of only those packages that produced a finding, and judge again. On a
    // large workspace that is the difference between a handful of doctest
    // builds and one per package.
    let mut candidates = verdict::judge(
        &workspace.packages,
        selected,
        &plain,
        &all,
        &doctests::DoctestEvidence::default(),
        &workspace.allowed,
    );
    candidates.retain(|finding| {
        // Doctests can spare unused normal/dev declarations and can turn an
        // unused normal declaration into a misplaced one. They cannot affect
        // build dependencies or a declaration already proven misplaced.
        finding.verdict == Verdict::Unused
            && finding.section != Section::Build
            && (Check::Unused.wanted(checks) || finding.section == Section::Normal)
    });
    let doctests = gather_doctests(manifest_path, workspace, &candidates)?;

    let findings = verdict::judge(&workspace.packages, selected, &plain, &all, &doctests, &workspace.allowed);

    let wanted: Vec<&verdict::Finding> = findings
        .iter()
        .filter(|finding| match finding.verdict {
            Verdict::Unused => Check::Unused.wanted(checks),
            Verdict::Misplaced => Check::Misplaced.wanted(checks),
        })
        .collect();

    if wanted.is_empty() {
        println!(
            "✅ No selected dependency problems found in {} {}.",
            selected.len(),
            if selected.len() == 1 { "package" } else { "packages" }
        );
        return Ok(false);
    }

    report_findings(&wanted);

    Ok(true)
}

#[cfg(test)]
fn doctest_evidence_with(
    manifest_path: &Path,
    workspace: &Workspace,
    candidates: &[verdict::Finding],
    executable: impl FnOnce() -> std::io::Result<PathBuf>,
    mut gather: impl FnMut(&Path, &str, &str, &Path, &Path) -> Result<doctests::PackageDoctests>,
) -> Result<doctests::DoctestEvidence> {
    let mut evidence = doctests::DoctestEvidence::default();
    if candidates.is_empty() {
        return Ok(evidence);
    }

    let shim = executable().into_app_err("failed to locate this executable to use as the doctest shim")?;
    let accused: BTreeSet<&Path> = candidates.iter().map(|finding| finding.manifest_path.as_path()).collect();

    for package in &workspace.packages {
        // Only a library target can have doctests; asking cargo for the
        // doctests of a bin-only package is an error, not an empty answer.
        if package.has_doctests && accused.contains(package.manifest_path.as_path()) {
            let package_spec = package.cargo_spec();
            let found = gather(
                manifest_path,
                &package_spec,
                &package.name,
                &workspace.evidence_target_dir.path().join("doctests"),
                &shim,
            )?;
            evidence.insert(package.manifest_path.clone(), found);
        }
    }

    Ok(evidence)
}

/// Report every source-level finding, grouped the way a reader fixes them.
#[cfg(test)]
fn report_findings(findings: &[&verdict::Finding]) {
    eprintln!(
        "❌ Found {} dependency {}:\n",
        findings.len(),
        if findings.len() == 1 { "problem" } else { "problems" }
    );

    for finding in findings {
        let section = dependency_section(finding.section);
        let table = dependency_table(finding.target.as_deref(), section);

        match finding.verdict {
            Verdict::Unused => {
                eprintln!("  {} {table} {}: no compiled unit loaded it.", finding.package, finding.name);
                eprintln!("      remove it from {table}, or preserve that scope while narrowing where it is declared.");
            }
            Verdict::Misplaced => {
                let destination = dependency_table(finding.target.as_deref(), "dev-dependencies");
                eprintln!("  {} {table} {}: only development units load it.", finding.package, finding.name);
                eprintln!("      move it to {destination}.");
            }
        }

        eprintln!("      {}", finding.manifest_path.display());
    }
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
            #[cfg(test)]
            has_doctests: package.targets.iter().any(|target| {
                target.kind.iter().any(|kind| {
                    matches!(
                        kind.to_string().as_str(),
                        "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
                    )
                })
            }),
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
mod source_campaign_tests {
    use super::*;

    #[test]
    fn dispatch_preserves_wrapper_precedence_arguments_and_subcommand_escape() {
        for (marker, subcommand, expected) in [
            (evidence::WRAPPER_VAR, "rustc", "compiler"),
            (doctests::RUSTDOC_WRAPPER_VAR, "input.rs", "rustdoc"),
            (doctests::CAPTURE_VAR, "input.rs", "shim"),
            (doctests::CAPTURE_VAR, SUBCOMMAND, "run"),
            ("unrelated", SUBCOMMAND, "run"),
        ] {
            let args = ["binary", subcommand, "last"].map(OsString::from);
            let status = dispatch_with(
                &args,
                |key| (key == marker).then(|| "capture".into()),
                |forwarded| {
                    assert_eq!(expected, "compiler");
                    assert_eq!(forwarded, &args[1..]);
                    Ok(ExitCode::SUCCESS)
                },
                |forwarded| {
                    assert_eq!(expected, "rustdoc");
                    assert_eq!(forwarded, &args[1..]);
                    Ok(ExitCode::SUCCESS)
                },
                |forwarded, capture| {
                    assert_eq!(expected, "shim");
                    assert_eq!(forwarded, &args[1..]);
                    assert_eq!(capture, Path::new("capture"));
                    Ok(ExitCode::SUCCESS)
                },
                || {
                    assert_eq!(expected, "run");
                    Ok(ExitCode::SUCCESS)
                },
            )
            .expect("the selected dispatch branch succeeds");
            assert_eq!(status, ExitCode::SUCCESS);
        }
    }

    fn cli(package: &str) -> Cli {
        Cli::try_parse_from(["cargo", SUBCOMMAND, "--manifest-path", "Cargo.toml", "--package", package])
            .expect("test CLI arguments are valid")
    }

    #[test]
    fn package_file_reader_rejects_malformed_disk_input_before_checks_or_fixing() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/invalid.packages");
        let cli = Cli::try_parse_from([
            OsString::from("cargo"),
            SUBCOMMAND.into(),
            "--package-file".into(),
            path.as_os_str().to_owned(),
            "--fix".into(),
        ])
        .expect("package-file supports --fix");
        let error = run(cli).expect_err("the second fixture entry contains whitespace");
        assert_eq!(
            error.to_string(),
            format!(
                "invalid package spec in {} at line 2: \"not a package name\"; expected an exact package name or name@version, without whitespace, comments, glob patterns, or command-line tokens",
                path.display()
            )
        );
    }

    #[test]
    fn empty_package_files_preserve_catalog_results_and_fix_without_compiling() {
        for fix in [false, true] {
            for status in [ExitCode::SUCCESS, ExitCode::FAILURE] {
                let mut args = vec!["cargo", SUBCOMMAND, "--package-file", "required.packages", "--require-workspace"];
                if fix {
                    args.push("--fix");
                }
                let result = run_with(
                    Cli::try_parse_from(args).expect("package-file supports catalog options"),
                    |path| {
                        assert_eq!(path, Path::new("required.packages"));
                        Ok(Vec::new())
                    },
                    |_| Ok("resolved.toml".into()),
                    |_| panic!("empty package files must not load compiler workspace context"),
                    |path, actual_fix, require_workspace| {
                        assert_eq!(path, Path::new("resolved.toml"));
                        assert_eq!(actual_fix, fix);
                        assert!(require_workspace);
                        Ok(status)
                    },
                    |_, _, _, _, _| panic!("empty package files must not compile packages"),
                )
                .expect("the global catalog check completes");
                assert_eq!(result, status);
            }
        }
    }

    #[test]
    fn package_files_combine_with_direct_selectors_and_reject_unknown_members_before_fixing() {
        for file_spec in ["fixture@1.2.3", "missing"] {
            let result = run_with(
                Cli::try_parse_from([
                    "cargo",
                    SUBCOMMAND,
                    "--package",
                    "fixture",
                    "--package-file",
                    "required.packages",
                    "--fix",
                ])
                .expect("direct and file selectors combine"),
                |_| Ok(format!("{file_spec}\n").into_bytes()),
                |_| Ok("resolved.toml".into()),
                |_| Ok(workspace(vec![package("fixture", true)])),
                |_, fix, _| {
                    assert_eq!(file_spec, "fixture@1.2.3", "invalid selectors must stop before fixing");
                    assert!(fix);
                    Ok(ExitCode::SUCCESS)
                },
                |_, flags, workspace, selected, _| {
                    assert_eq!(flags, ["--package", "[f]ixture"].map(OsString::from));
                    assert_eq!(selected, &BTreeSet::from([workspace.packages[0].manifest_path.clone()]));
                    Ok(false)
                },
            );
            if file_spec == "missing" {
                assert!(
                    result
                        .expect_err("unknown file selectors must fail")
                        .to_string()
                        .contains("missing")
                );
            } else {
                assert_eq!(result.expect("file selection runs source checks"), ExitCode::SUCCESS);
            }
        }
    }

    #[test]
    fn blank_line_only_package_files_fail_before_any_check_or_fix() {
        for contents in ["\n", "\r\n\r\n"] {
            let result = run_with(
                Cli::try_parse_from(["cargo", SUBCOMMAND, "--package-file", "required.packages", "--fix"])
                    .expect("package-file supports --fix"),
                |_| Ok(contents.as_bytes().to_vec()),
                |_| panic!("invalid package files must stop before reading manifests"),
                |_| panic!("invalid package files must not load compiler context"),
                |_, _, _| panic!("invalid package files must not check or fix the catalog"),
                |_, _, _, _, _| panic!("invalid package files must not compile packages"),
            );
            let error = result.expect_err("nonempty whitespace-only files must not become empty selections");
            assert!(
                error
                    .to_string()
                    .contains("required.packages contains whitespace but no package specs"),
                "{error}"
            );
        }
    }

    #[test]
    fn run_preserves_all_error_boundaries_and_combines_catalog_and_source_findings() {
        for failing_stage in 0..5 {
            let result = run_with(
                cli(if failing_stage == 2 { "missing" } else { "fixture" }),
                |_| panic!("no package file was supplied"),
                |_| {
                    if failing_stage == 0 {
                        Err(ohno::app_err!("root failed"))
                    } else {
                        Ok("resolved.toml".into())
                    }
                },
                |path| {
                    assert_eq!(path, Path::new("resolved.toml"));
                    if failing_stage == 1 {
                        Err(ohno::app_err!("workspace failed"))
                    } else {
                        Ok(workspace(vec![package("fixture", true)]))
                    }
                },
                |path, fix, require| {
                    assert_eq!(path, Path::new("resolved.toml"));
                    assert!(!fix);
                    assert!(!require);
                    if failing_stage == 3 {
                        Err(ohno::app_err!("catalog failed"))
                    } else {
                        Ok(ExitCode::SUCCESS)
                    }
                },
                |path, flags, workspace, selected, checks| {
                    assert_eq!(path, Path::new("resolved.toml"));
                    assert_eq!(flags, [OsString::from("--package"), OsString::from("[f]ixture"),]);
                    assert_eq!(selected, &BTreeSet::from([workspace.packages[0].manifest_path.clone()]));
                    assert_eq!(checks, []);
                    Err(ohno::app_err!("source failed"))
                },
            );
            let error = result.expect_err("every injected stage failure propagates");
            let expected = ["root failed", "workspace failed", "missing", "catalog failed", "source failed"][failing_stage];
            assert!(error.to_string().contains(expected), "{error}");
        }
        for catalog_failed in [false, true] {
            for source_failed in [false, true] {
                let result = run_with(
                    cli("fixture"),
                    |_| panic!("no package file was supplied"),
                    |_| Ok("resolved.toml".into()),
                    |_| Ok(workspace(vec![package("fixture", true)])),
                    |_, _, _| Ok(if catalog_failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }),
                    |_, _, _, _, _| Ok(source_failed),
                )
                .expect("both check stages complete");
                assert_eq!(
                    result,
                    if catalog_failed || source_failed {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                );
            }
        }
    }

    fn write_manifest(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("fixture manifests have a parent")).expect("fixture directory exists");
        fs::write(path, text).expect("fixture manifest is writable");
    }

    #[test]
    fn workspace_resolution_returns_canonicalization_errors_after_reading_a_valid_package() {
        let manifest = Path::new("fixture/Cargo.toml");
        let read = std::cell::Cell::new(false);
        let error = workspace_manifest_resolved_with(
            manifest,
            |_| panic!("failed canonicalization must stop before workspace membership queries"),
            |path| {
                assert_eq!(path, manifest);
                assert!(read.get(), "the valid package must be read before canonicalization");
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected canonicalization failure",
                ))
            },
            |path| {
                assert_eq!(path, manifest);
                assert!(!read.replace(true), "the supplied manifest is read exactly once");
                detect::parse_manifest("[package]\nname='fixture'\nversion='0.1.0'\n", path)
            },
            |_| panic!("failed canonicalization must stop before ancestor classification"),
        )
        .unwrap_err();
        assert_eq!(error.message(), "injected canonicalization failure");
        assert!(
            error.to_string().contains(&format!("failed to resolve {}", manifest.display())),
            "{error}"
        );
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("the injected canonicalization error is preserved");
        assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(cause.to_string(), "injected canonicalization failure");
    }

    #[test]
    fn ancestor_resolution_skips_missing_and_nonworkspace_manifests_and_propagates_errors() {
        let directory = tempfile::tempdir().expect("fixture directory exists");
        let root = directory.path().canonicalize().expect("fixture directory is canonical");
        let root_manifest = root.join("Cargo.toml");
        let intermediate = root.join("nested").join("Cargo.toml");
        let member = root.join("nested").join("missing").join("member").join("Cargo.toml");
        write_manifest(&root_manifest, "[workspace]\n");
        write_manifest(&intermediate, "[package]\nname='intermediate'\nversion='0.1.0'\n");
        write_manifest(&member, "[package]\nname='member'\nversion='0.1.0'\n");
        let resolved = workspace_manifest_with(&member, |path| {
            assert_eq!(path, root_manifest);
            Ok(vec![root.join("unrelated").join("Cargo.toml"), member.clone()])
        })
        .expect("a later matching workspace is resolved");
        assert_eq!(resolved, root_manifest);
        let error = workspace_manifest_with(&member, |_| Err(ohno::app_err!("members unavailable")))
            .expect_err("member enumeration failure propagates");
        assert!(error.to_string().contains("members unavailable"), "{error}");
        assert_eq!(
            workspace_manifest_with(&root_manifest, |_| panic!("a root needs no enumeration")).expect("root is accepted"),
            root_manifest
        );
        write_manifest(&intermediate, "not valid toml ]");
        workspace_manifest_with(&member, |_| panic!("invalid ancestor stops enumeration")).expect_err("invalid ancestor propagates");
        workspace_manifest_with(&root.join("absent.toml"), |_| panic!("missing input stops enumeration"))
            .expect_err("missing input propagates");
    }

    #[test]
    fn a_link_to_a_workspace_uses_the_manifest_that_cargo_can_open() {
        let link = Path::new("outer/linked/Cargo.toml");
        let root = Path::new("actual/workspace/Cargo.toml");
        for (target, expected) in [(root, root), (Path::new("config/workspace.toml"), link)] {
            let resolved = workspace_manifest_resolved_with(
                link,
                |_| panic!("a supplied workspace must not enumerate an enclosing workspace"),
                |path| {
                    assert_eq!(path, link);
                    Ok(target.to_path_buf())
                },
                |path| {
                    assert_eq!(path, link);
                    detect::parse_manifest("[workspace]\n", path)
                },
                |_| panic!("a supplied workspace must not search its ancestors"),
            )
            .unwrap();
            assert_eq!(resolved, expected);
        }
    }

    #[test]
    fn empty_catalog_is_successful_without_member_enumeration() {
        let directory = tempfile::tempdir().expect("fixture directory exists");
        let manifest = directory.path().join("Cargo.toml");
        write_manifest(&manifest, "[workspace]\n");
        assert_eq!(
            catalog_check_with_hook(&manifest, false, false, |_| panic!("empty catalogs need no Cargo metadata"))
                .expect("an empty catalog is successful"),
            ExitCode::SUCCESS
        );
    }

    #[test]
    fn exclusions_preserve_missing_matches_and_reject_ambiguous_selectors() {
        let packages = [package("fixture", true)];
        let selection = PackageSelection {
            packages: Vec::new(),
            workspace: true,
            exclude: vec!["missing".into()],
        };
        assert_eq!(
            selection.resolve(&packages).expect("missing excludes are allowed"),
            BTreeSet::from([packages[0].manifest_path.clone()])
        );
        let mut second = package("fixture", true);
        second.version = "2.0.0".into();
        second.manifest_path = PathBuf::from("second").join("Cargo.toml");
        let packages = [package("fixture", true), second];
        let selection = PackageSelection {
            packages: Vec::new(),
            workspace: true,
            exclude: vec!["fixture".into()],
        };
        let error = selection.resolve(&packages).expect_err("ambiguous exclusions must return errors");
        assert!(error.to_string().contains("matched more than one workspace member"), "{error}");
    }

    #[test]
    fn workspace_metadata_and_canonicalization_failures_preserve_manifest_context() {
        let manifest = Path::new("Cargo.toml");
        let error = workspace_of_with(manifest, || {
            Err(cargo_metadata::Error::Io(std::io::Error::other("metadata unavailable")))
        })
        .err()
        .expect("metadata errors must propagate instead of panicking");
        assert!(
            error
                .to_string()
                .contains("failed to enumerate the workspace members of Cargo.toml"),
            "{error}"
        );
        let error = canonical_manifest(manifest, Err(std::io::Error::other("canonicalization unavailable")))
            .expect_err("canonicalization errors must propagate instead of panicking");
        assert!(error.to_string().contains("failed to resolve Cargo.toml"), "{error}");
    }

    fn metadata(root: &Path, manifests: &[PathBuf]) -> cargo_metadata::Metadata {
        let packages = manifests.iter().enumerate().map(|(index, path)| serde_json::json!({
            "name": format!("package{index}"), "version": "1.2.3", "id": format!("path+file:///fixture{index}#package{index}@1.2.3"),
            "license": null, "license_file": null, "description": null, "source": null, "dependencies": [],
            "targets": [{"kind":["bin"], "crate_types":["bin"], "name":"binary", "src_path":root.join("main.rs"), "edition":"2024", "doc":true, "doctest":false, "test":true},
                        {"kind":["rlib", "bin"], "crate_types":["rlib"], "name":"library", "src_path":root.join("lib.rs"), "edition":"2024", "doc":true, "doctest":true, "test":true}],
            "features": {}, "manifest_path": path, "metadata": {}, "publish": null,
            "authors": [], "categories": [], "keywords": [], "readme": null, "repository": null,
            "homepage": null, "documentation": null, "edition":"2024", "links":null, "default_run":null, "rust_version":null
        })).collect::<Vec<_>>();
        serde_json::from_value(serde_json::json!({
            "workspace_members": packages.iter().map(|package| package["id"].clone()).collect::<Vec<_>>(),
            "workspace_default_members": [], "packages": packages, "resolve":null, "target_directory":root.join("target"),
            "workspace_root": root, "version":1, "metadata":{}
        }))
        .expect("the synthetic metadata follows Cargo's JSON format")
    }

    #[test]
    fn workspace_materialization_preserves_targets_paths_allowlists_and_filesystem_errors() {
        let directory = tempfile::tempdir().expect("fixture directory exists");
        let root = directory.path();
        let manifest = root.join("Cargo.toml");
        let member = root.join("member").join("Cargo.toml");
        write_manifest(
            &manifest,
            "[workspace]\n[workspace.metadata.unused-deps]\nallowed=['root-allowed']\n",
        );
        write_manifest(
            &member,
            "[package]\nname='member'\nversion='1.2.3'\n[package.metadata.unused-deps]\nallowed=['member-allowed']\n[dependencies]\ndep='1'\n",
        );
        let workspace = workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), create_evidence_directory)
            .expect("valid metadata is materialized");
        assert_eq!(
            workspace.evidence_target_dir.path().parent(),
            Some(root.join("target").join("unused-deps").as_path())
        );
        assert!(
            workspace
                .evidence_target_dir
                .path()
                .file_name()
                .expect("run directory has a name")
                .to_string_lossy()
                .starts_with("run-")
        );
        assert_eq!(workspace.allowed, BTreeSet::from(["root-allowed".to_owned()]));
        assert_eq!(workspace.packages.len(), 1);
        assert_eq!(workspace.packages[0].manifest_path, member);
        assert!(workspace.packages[0].has_doctests);
        assert_eq!(workspace.packages[0].declared[0].name, "dep");
        assert_eq!(workspace.packages[0].allowed, BTreeSet::from(["member-allowed".to_owned()]));
        workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), |_| {
            Err(std::io::Error::other("run directory unavailable"))
        })
        .err()
        .expect("run directory failure propagates");
        write_manifest(&member, "[package.metadata.unused-deps]\nallowed=123\n");
        workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), create_evidence_directory)
            .err()
            .expect("invalid package allowlist propagates");
        fs::remove_file(&member).expect("member fixture can be removed");
        workspace_from(&manifest, metadata(root, std::slice::from_ref(&member)), create_evidence_directory)
            .err()
            .expect("missing member manifest propagates");
        write_manifest(&manifest, "[workspace.metadata.unused-deps]\nallowed=123\n");
        workspace_from(&manifest, metadata(root, &[]), create_evidence_directory)
            .err()
            .expect("invalid root catalog propagates");
        fs::remove_file(&manifest).expect("root fixture can be removed");
        workspace_from(&manifest, metadata(root, &[]), create_evidence_directory)
            .err()
            .expect("missing root manifest propagates");
        write_manifest(&manifest, "[workspace]\n");
        fs::remove_dir_all(root.join("target")).expect("target fixture can be removed");
        fs::write(root.join("target"), "").expect("blocking target file exists");
        workspace_from(&manifest, metadata(root, &[]), create_evidence_directory)
            .err()
            .expect("evidence root creation failure propagates");
    }

    fn package(name: &str, has_doctests: bool) -> verdict::Package {
        verdict::Package {
            name: name.to_owned(),
            version: "1.2.3".to_owned(),
            manifest_path: PathBuf::from(name).join("Cargo.toml"),
            declared: vec![],
            allowed: BTreeSet::new(),
            has_doctests,
        }
    }

    fn workspace(packages: Vec<verdict::Package>) -> Workspace {
        Workspace {
            packages,
            allowed: BTreeSet::new(),
            evidence_target_dir: tempfile::tempdir().expect("evidence directory exists"),
        }
    }

    fn finding(package: &verdict::Package, section: Section) -> verdict::Finding {
        verdict::Finding {
            package: package.name.clone(),
            manifest_path: package.manifest_path.clone(),
            name: "dependency".to_owned(),
            section,
            target: None,
            verdict: Verdict::Unused,
        }
    }

    #[test]
    fn source_collection_preserves_both_passes_and_each_failure_boundary() {
        let workspace = workspace(Vec::new());
        let selected = BTreeSet::new();
        let flags = [OsString::from("--workspace")];
        for failing_pass in [0, 1, 2] {
            let mut calls = 0;
            let error = source_checks_with(
                Path::new("Cargo.toml"),
                &flags,
                &workspace,
                &selected,
                &[],
                |manifest, selection, target, all_targets| {
                    assert_eq!(manifest, Path::new("Cargo.toml"));
                    assert_eq!(selection, flags);
                    assert_eq!(
                        target,
                        workspace
                            .evidence_target_dir
                            .path()
                            .join(if calls == 0 { "plain" } else { "all-targets" })
                    );
                    assert_eq!(all_targets, calls != 0);
                    let current = calls;
                    calls += 1;
                    if current == failing_pass {
                        Err(ohno::app_err!("evidence pass {current} failed"))
                    } else {
                        Ok(evidence::Evidence::default())
                    }
                },
                |_, _, candidates| {
                    assert!(candidates.is_empty());
                    assert_eq!(failing_pass, 2);
                    Err(ohno::app_err!("doctest pass failed"))
                },
            )
            .expect_err("every evidence failure must propagate");
            assert!(
                error.to_string().contains(if failing_pass == 2 {
                    "doctest pass failed"
                } else {
                    "evidence pass"
                }),
                "{error}"
            );
            assert_eq!(calls, if failing_pass == 0 { 1 } else { 2 });
        }
    }

    #[test]
    fn doctest_candidates_obey_section_and_requested_check_rules() {
        let mut package = package("fixture", true);
        package.declared = [Section::Normal, Section::Development, Section::Build]
            .map(|section| detect::Declared {
                name: format!("{section:?}"),
                section,
                target: None,
                optional: false,
                feature_referenced: false,
            })
            .to_vec();
        let selected = BTreeSet::from([package.manifest_path.clone()]);
        let workspace = workspace(vec![package]);
        for check in [Check::Unused, Check::Misplaced] {
            let found = source_checks_with(
                Path::new("Cargo.toml"),
                &[],
                &workspace,
                &selected,
                &[check],
                |_, _, _, _| Ok(evidence::Evidence::default()),
                |_, _, candidates| {
                    let sections = candidates.iter().map(|finding| finding.section).collect::<Vec<_>>();
                    assert_eq!(
                        sections,
                        if check == Check::Unused {
                            vec![Section::Normal, Section::Development]
                        } else {
                            vec![Section::Normal]
                        }
                    );
                    Ok(doctests::DoctestEvidence::default())
                },
            )
            .expect("empty evidence is valid");
            assert_eq!(found, check == Check::Unused);
        }
    }

    #[test]
    fn doctest_dispatch_is_lazy_and_collects_only_accused_libraries() {
        let workspace = workspace(vec![
            package("accused", true),
            package("unaccused", true),
            package("binary", false),
            package("café", true),
        ]);
        doctest_evidence_with(
            Path::new("Cargo.toml"),
            &workspace,
            &[],
            || panic!("empty candidates need no shim"),
            |_, _, _, _, _| panic!("empty candidates need no doctests"),
        )
        .expect("empty candidates are valid");
        let candidates = [
            finding(&workspace.packages[0], Section::Normal),
            finding(&workspace.packages[2], Section::Normal),
            finding(&workspace.packages[3], Section::Normal),
        ];
        let mut calls = 0;
        doctest_evidence_with(
            Path::new("Cargo.toml"),
            &workspace,
            &candidates,
            || Ok("shim".into()),
            |manifest, selector, capture_name, target, shim| {
                calls += 1;
                assert_eq!(manifest, Path::new("Cargo.toml"));
                match capture_name {
                    "accused" => assert_eq!(selector, "[a]ccused"),
                    "café" => assert_eq!(selector, "[c]afé"),
                    _ => panic!("unexpected doctest package: {capture_name}"),
                }
                assert_eq!(target, workspace.evidence_target_dir.path().join("doctests"));
                assert_eq!(shim, Path::new("shim"));
                Ok(doctests::PackageDoctests::default())
            },
        )
        .expect("only the accused library is collected");
        assert_eq!(calls, 2);
        let error = doctest_evidence_with(
            Path::new("Cargo.toml"),
            &workspace,
            &candidates,
            || Err(std::io::Error::other("executable unavailable")),
            |_, _, _, _, _| panic!("shim failure stops collection"),
        )
        .expect_err("shim lookup failure propagates");
        assert!(
            error
                .to_string()
                .contains("failed to locate this executable to use as the doctest shim"),
            "{error}"
        );
        let error = doctest_evidence_with(
            Path::new("Cargo.toml"),
            &workspace,
            &candidates,
            || Ok("shim".into()),
            |_, _, _, _, _| Err(ohno::app_err!("collection failed")),
        )
        .expect_err("package doctest collection failure propagates");
        assert!(error.to_string().contains("collection failed"), "{error}");
    }

    #[test]
    fn reported_dependency_tables_preserve_every_section_and_target() {
        for (section, name) in [
            (Section::Normal, "dependencies"),
            (Section::Development, "dev-dependencies"),
            (Section::Build, "build-dependencies"),
        ] {
            assert_eq!(dependency_section(section), name);
            assert_eq!(dependency_table(None, dependency_section(section)), format!("[{name}]"));
            assert_eq!(
                dependency_table(Some("cfg(windows)"), dependency_section(section)),
                format!("[target.'cfg(windows)'.{name}]")
            );
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod selection_tests {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use clap::Parser;

    use super::{Check, Cli, PackageSelection, package_specs, resolve_selectors, verdict, verify_members_unchanged};

    #[test]
    fn membership_comparison_ignores_order() {
        let [alpha, beta] = ["alpha/Cargo.toml", "beta/Cargo.toml"].map(PathBuf::from);
        let reordered = vec![beta.clone(), alpha.clone()];
        verify_members_unchanged(&[alpha, beta], Ok(reordered)).unwrap();
    }

    #[test]
    fn membership_comparison_rejects_a_new_member() {
        let error = verify_members_unchanged(&[], Ok(vec![PathBuf::from("new/Cargo.toml")])).unwrap_err();
        assert_eq!(
            error.message(),
            "workspace membership changed while the check was running; not writing"
        );
    }

    #[test]
    fn membership_lookup_failure_is_returned_instead_of_panicking() {
        let error = verify_members_unchanged(&[], Err(ohno::app_err!("metadata lookup failed"))).unwrap_err();
        assert_eq!(error.message(), "metadata lookup failed");
    }

    #[test]
    fn package_files_accept_line_endings_bom_and_multiple_inputs_without_trimming_specs() {
        let files = ["first.packages", "second.packages"].map(PathBuf::from);
        let packages = package_specs(vec!["direct".into()], &files, |path| {
            Ok(if path == files[0] {
                "\u{feff}alpha\r\n\r\nbeta@1.2.3\r\n".as_bytes().to_vec()
            } else {
                assert_eq!(path, files[1]);
                b"\ngamma-delta\ngamma_delta\n".to_vec()
            })
        })
        .expect("valid file sources combine");
        assert_eq!(packages, ["direct", "alpha", "beta@1.2.3", "gamma-delta", "gamma_delta"]);
    }

    #[test]
    fn package_file_errors_identify_the_input_and_malformed_line() {
        let files = [PathBuf::from("required.packages")];
        for spec in [
            " ",
            "\t",
            " alpha",
            "alpha ",
            "alpha beta",
            "#comment",
            "--workspace",
            "alpha*",
            "alpha?",
            "@1",
            "alpha@",
            "alpha@1@2",
            "alpha@1.2.3 ",
            "alpha@1. 2.3",
            "alpha@1.2.3\u{a0}",
            "alpha\u{a0}",
            "\u{feff}alpha",
        ] {
            let error =
                package_specs(Vec::new(), &files, |_| Ok(format!("valid\n{spec}\n").into_bytes())).expect_err("malformed lines must fail");
            assert_eq!(
                error.to_string(),
                format!(
                    "invalid package spec in required.packages at line 2: {spec:?}; expected an exact package name or name@version, without whitespace, comments, glob patterns, or command-line tokens"
                )
            );
        }
        let error = package_specs(Vec::new(), &files, |_| Ok(vec![0xff])).expect_err("invalid UTF-8 must fail");
        assert_eq!(
            error.to_string().split(" (at ").next(),
            Some(
                "invalid utf-8 sequence of 1 bytes from index 0\n> package file required.packages is not valid UTF-8; save it as UTF-8 with one package spec per line"
            )
        );
        for kind in [std::io::ErrorKind::NotFound, std::io::ErrorKind::PermissionDenied] {
            let error = package_specs(Vec::new(), &files, |path| {
                assert_eq!(path, Path::new("required.packages"));
                Err(std::io::Error::new(kind, "injected read failure"))
            })
            .expect_err("missing and unreadable files must fail");
            assert_eq!(
                error.to_string().split(" (at ").next(),
                Some(
                    "injected read failure\n> failed to read package file required.packages; supply a readable UTF-8 file with one package spec per line"
                )
            );
            assert_eq!(error.message(), "injected read failure");
        }
    }

    #[test]
    fn package_file_cli_preserves_workspace_conflicts_and_requires_a_path() {
        Cli::try_parse_from([
            "cargo",
            "unused-deps",
            "--package-file",
            "first.packages",
            "--package-file",
            "second.packages",
            "-p",
            "direct",
        ])
        .expect("package files are repeatable and combine with direct packages");
        for (args, kind, argument) in [
            (
                vec!["--package-file", "required.packages", "--workspace"],
                clap::error::ErrorKind::ArgumentConflict,
                "--package-file <PATH>",
            ),
            (
                vec!["--package-file"],
                clap::error::ErrorKind::InvalidValue,
                "--package-file <PATH>",
            ),
        ] {
            let error =
                Cli::try_parse_from(["cargo", "unused-deps"].into_iter().chain(args)).expect_err("invalid selector combinations must fail");
            assert_eq!(error.kind(), kind);
            assert_eq!(
                error.get(clap::error::ContextKind::InvalidArg),
                Some(&clap::error::ContextValue::String(argument.into()))
            );
        }
    }

    #[test]
    fn version_qualified_selectors_resolve_and_errors_are_propagated() {
        let packages = [verdict::Package {
            name: "fixture".to_owned(),
            version: "1.2.3".to_owned(),
            manifest_path: PathBuf::from("fixture").join("Cargo.toml"),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
            has_doctests: false,
        }];
        assert_eq!(
            resolve_selectors(&packages, &["fixture@1.2.3".to_owned()], false).expect("qualified selector matches"),
            BTreeSet::from([packages[0].manifest_path.clone()])
        );
        let selection = PackageSelection {
            packages: vec!["missing".to_owned()],
            workspace: false,
            exclude: Vec::new(),
        };
        selection.resolve(&packages).expect_err("a missing selected package is an error");
        let selection = PackageSelection {
            packages: Vec::new(),
            workspace: true,
            exclude: vec!["fixture".to_owned()],
        };
        assert!(selection.resolve(&packages).expect("a matching exclusion resolves").is_empty());
    }

    #[test]
    fn check_filtering_selects_only_requested_findings() {
        assert!(Check::Unused.wanted(&[]));
        assert!(Check::Unused.wanted(&[Check::Unused]));
        assert!(!Check::Unused.wanted(&[Check::Misplaced]));
    }

    #[test]
    fn explicit_packages_resolve_once_and_forward_exact_workspace_patterns() {
        let selection = PackageSelection {
            packages: vec!["alpha".to_owned(), "alpha@1.0.0".to_owned(), "café".to_owned()],
            workspace: false,
            exclude: Vec::new(),
        };
        let packages = [
            verdict::Package {
                name: "alpha".to_owned(),
                version: "1.0.0".to_owned(),
                manifest_path: PathBuf::from("alpha").join("Cargo.toml"),
                declared: Vec::new(),
                allowed: BTreeSet::new(),
                has_doctests: false,
            },
            verdict::Package {
                name: "café".to_owned(),
                version: "1.0.0".to_owned(),
                manifest_path: PathBuf::from("cafe").join("Cargo.toml"),
                declared: Vec::new(),
                allowed: BTreeSet::new(),
                has_doctests: false,
            },
            verdict::Package {
                name: "beta".to_owned(),
                version: "1.0.0".to_owned(),
                manifest_path: PathBuf::from("beta").join("Cargo.toml"),
                declared: Vec::new(),
                allowed: BTreeSet::new(),
                has_doctests: false,
            },
        ];
        let selected = selection.resolve(&packages).expect("the selectors resolve");
        assert_eq!(
            selection.flags(&packages, &selected),
            [
                OsString::from("--package"),
                OsString::from("[a]lpha"),
                OsString::from("--package"),
                OsString::from("[c]afé"),
            ]
        );
    }

    #[test]
    fn workspace_and_exclude_flags_are_preserved() {
        let workspace = PackageSelection {
            packages: Vec::new(),
            workspace: true,
            exclude: vec!["beta@1.0.0".to_owned()],
        };
        let packages = [verdict::Package {
            name: "beta".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: PathBuf::from("beta").join("Cargo.toml"),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
            has_doctests: false,
        }];
        let selected = workspace.resolve(&packages).expect("the workspace selection resolves");
        assert_eq!(
            workspace.flags(&packages, &selected),
            [
                OsString::from("--workspace"),
                OsString::from("--exclude"),
                OsString::from("beta@1.0.0"),
            ]
        );
    }

    #[test]
    fn unmatched_exclude_is_forwarded_unchanged() {
        let workspace = PackageSelection {
            packages: Vec::new(),
            workspace: true,
            exclude: vec!["optional@9.9.9".to_owned()],
        };
        let packages = [verdict::Package {
            name: "fixture".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: PathBuf::from("fixture").join("Cargo.toml"),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
            has_doctests: false,
        }];
        let selected = workspace.resolve(&packages).expect("a missing exclusion is ignored locally");
        assert_eq!(selected, BTreeSet::from([packages[0].manifest_path.clone()]));
        assert_eq!(
            workspace.flags(&packages, &selected),
            [
                OsString::from("--workspace"),
                OsString::from("--exclude"),
                OsString::from("optional@9.9.9"),
            ]
        );
    }

    #[test]
    fn ambiguous_package_names_require_a_version() {
        let packages = [("one", "1.0.0"), ("two", "2.0.0")].map(|(path, version)| verdict::Package {
            name: "same".to_owned(),
            version: version.to_owned(),
            manifest_path: PathBuf::from(path),
            declared: Vec::new(),
            allowed: BTreeSet::new(),
            has_doctests: false,
        });

        let error = resolve_selectors(&packages, &["same".to_owned()], false).expect_err("ambiguous selectors must fail");
        assert!(error.to_string().contains("matched more than one workspace member"));
    }

    #[test]
    fn missing_exclusions_are_ignored_locally_for_cargo_to_warn_about() {
        assert!(
            resolve_selectors(&[], &["optional".to_owned()], true)
                .expect("missing excludes are allowed")
                .is_empty()
        );
    }
}

#[cfg(test)]
// Miri runs with filesystem isolation, and these tests need real files in a
// real temp directory.
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fs;

    use ohno::app_err;
    use tempfile::TempDir;

    use super::{
        CheckStage, WriteBackStep, catalog_check, catalog_check_with_hook, workspace_manifest_resolved_with, write_back,
        write_back_with_fault,
    };
    use crate::detect::parse_manifest;

    #[test]
    fn survivor_ancestor_search_does_not_reopen_the_supplied_package_manifest() {
        let input = std::path::Path::new("input-member/Cargo.toml");
        let canonical = std::path::Path::new("workspace/member/Cargo.toml");
        let enclosing = std::path::Path::new("workspace/Cargo.toml");
        let mut reads = Vec::new();
        let mut inspected = Vec::new();
        let result = workspace_manifest_resolved_with(
            input,
            |_| panic!("injected package documents are never workspaces"),
            |_| Ok(canonical.to_path_buf()),
            |path| {
                reads.push(path.to_path_buf());
                if path == canonical {
                    return Err(app_err!("the package manifest disappeared after its first read"));
                }
                parse_manifest("[package]\nname='member'\nversion='0.1.0'\n", path)
            },
            |path| {
                inspected.push(path.to_path_buf());
                path == canonical || path == enclosing
            },
        )
        .unwrap();
        assert_eq!(result, input);
        assert_eq!(reads, [input, enclosing]);
        assert_eq!(inspected, [enclosing, std::path::Path::new("Cargo.toml")]);
    }

    fn write_member(path: &std::path::Path, name: &str, body: &str) {
        fs::create_dir_all(path.join("src")).expect("create member source directory");
        fs::write(path.join("src/lib.rs"), "").expect("write member source");
        fs::write(
            path.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n{body}"),
        )
        .expect("write member manifest");
    }

    #[test]
    fn check_propagates_root_read_parse_and_catalog_errors() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let manifest = dir.path().join("Cargo.toml");

        let read_error = catalog_check(&manifest, false, false).expect_err("a missing root manifest must fail");
        assert!(read_error.to_string().contains("failed to read"), "unexpected error: {read_error}");

        fs::write(&manifest, "[workspace").expect("write malformed root manifest");
        let parse_error = catalog_check(&manifest, false, false).expect_err("malformed TOML must fail");
        assert!(
            parse_error.to_string().contains("failed to parse"),
            "unexpected error: {parse_error}"
        );

        fs::write(&manifest, "[workspace]\ndependencies = \"invalid\"\n").expect("write invalid catalog");
        let catalog_error = catalog_check(&manifest, false, false).expect_err("an invalid catalog must fail");
        assert!(
            catalog_error.to_string().contains("[workspace.dependencies] must be a table"),
            "unexpected error: {catalog_error}"
        );
    }

    #[test]
    fn check_propagates_member_enumeration_errors() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let manifest = dir.path().join("Cargo.toml");
        fs::write(
            &manifest,
            "[workspace]\nmembers = [\"missing\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
        )
        .expect("write workspace");

        let error = catalog_check(&manifest, false, false).expect_err("invalid workspace membership must fail");

        assert!(
            error.to_string().contains("failed to enumerate the workspace members"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn check_propagates_member_read_errors() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let manifest = dir.path().join("Cargo.toml");
        let member = dir.path().join("member");
        fs::write(
            &manifest,
            "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
        )
        .expect("write workspace");
        write_member(&member, "member", "");

        let error = catalog_check_with_hook(&manifest, false, false, |stage| {
            if stage == CheckStage::MembersEnumerated {
                fs::remove_file(member.join("Cargo.toml")).expect("remove member manifest");
            }
        })
        .expect_err("a disappearing member manifest must fail");

        assert!(error.to_string().contains("failed to read"), "unexpected error: {error}");
    }

    #[test]
    fn check_propagates_membership_changes_before_fixing() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let manifest = dir.path().join("Cargo.toml");
        let member = dir.path().join("member");
        let newcomer = dir.path().join("newcomer");
        fs::write(
            &manifest,
            "[workspace]\nmembers = [\"*\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
        )
        .expect("write workspace");
        write_member(&member, "member", "");

        let error = catalog_check_with_hook(&manifest, true, false, |stage| {
            if stage == CheckStage::InheritanceCollected {
                write_member(&newcomer, "newcomer", "");
            }
        })
        .expect_err("changed workspace membership must abort the fix");

        assert!(
            error
                .to_string()
                .contains("workspace membership changed while the check was running"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn check_propagates_write_back_errors() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let manifest = dir.path().join("Cargo.toml");
        let member = dir.path().join("member");
        fs::write(
            &manifest,
            "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\nunused = \"1\"\n",
        )
        .expect("write workspace");
        write_member(&member, "member", "");

        let error = catalog_check_with_hook(&manifest, true, false, |stage| {
            if stage == CheckStage::MembersVerified {
                fs::write(
                    &manifest,
                    "[workspace]\nmembers = [\"member\"]\n\n[workspace.dependencies]\ncompeting = \"1\"\n",
                )
                .expect("write competing edit");
            }
        })
        .expect_err("a competing edit must abort the fix");

        assert!(
            error.to_string().contains("changed on disk while the check was running"),
            "unexpected error: {error}"
        );
    }

    /// The unchanged-input guard cannot be driven from an integration test: the
    /// window it protects is between the read and the write of a single run, so
    /// forcing a change inside it would mean racing a child process. Exercised
    /// directly instead.
    #[test]
    fn write_back_replaces_a_manifest_that_is_unchanged() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("Cargo.toml");
        fs::write(&path, "original").expect("failed to seed the manifest");

        write_back(&path, "original", &[], "replacement").expect("an unchanged manifest is replaced");

        assert_eq!(fs::read_to_string(&path).expect("failed to read back"), "replacement");
    }

    #[test]
    fn write_back_propagates_each_atomic_replacement_failure() {
        for step in [
            WriteBackStep::Resolve,
            WriteBackStep::Read,
            WriteBackStep::Metadata,
            WriteBackStep::Create,
            WriteBackStep::Write,
            WriteBackStep::Permissions,
            WriteBackStep::Persist,
        ] {
            let dir = TempDir::new().expect("failed to create temp dir");
            let path = dir.path().join("Cargo.toml");
            fs::write(&path, "original").expect("failed to seed the manifest");

            let error = write_back_with_fault(&path, "original", &[], "replacement", Some(step))
                .expect_err("injected I/O failures must be returned");

            assert_eq!(error.to_string(), format!("injected {step:?} failure"));
            assert_eq!(
                fs::read_to_string(&path).expect("failed to read back"),
                "original",
                "{step:?} failure must not replace the manifest"
            );
        }
    }

    #[test]
    fn write_back_returns_real_resolve_and_read_errors() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let missing = dir.path().join("missing.toml");
        let resolve_error = write_back(&missing, "", &[], "replacement").expect_err("missing path must fail");
        assert!(
            resolve_error.to_string().contains("failed to resolve"),
            "unexpected error: {resolve_error}"
        );

        let read_error = write_back(dir.path(), "", &[], "replacement").expect_err("a directory is not a manifest");
        assert!(
            read_error.to_string().contains("failed to re-read"),
            "unexpected error: {read_error}"
        );
    }

    #[test]
    fn write_back_refuses_a_manifest_that_changed_under_it() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("Cargo.toml");
        fs::write(&path, "edited by someone else").expect("failed to seed the manifest");

        let error = write_back(&path, "original", &[], "replacement").expect_err("a changed manifest is refused");

        assert!(
            error.to_string().contains("changed on disk while the check was running"),
            "unexpected error: {error}"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("failed to read back"),
            "edited by someone else",
            "the competing edit must survive"
        );
    }

    #[test]
    fn write_back_refuses_a_member_manifest_that_changed_under_it() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let root = dir.path().join("Cargo.toml");
        let member = dir.path().join("member.toml");
        fs::write(&root, "original").expect("failed to seed the root manifest");
        fs::write(&member, "edited by someone else").expect("failed to seed the member manifest");
        let inputs = [crate::detect::ManifestInput {
            path: member,
            contents: "member original".to_owned(),
        }];

        let error = write_back(&root, "original", &inputs, "replacement").expect_err("a changed member manifest is refused");

        assert!(
            error.to_string().contains("changed on disk while the check was running"),
            "unexpected error: {error}"
        );
        assert_eq!(
            fs::read_to_string(&root).expect("failed to read back"),
            "original",
            "the root manifest must not be replaced"
        );
    }

    #[test]
    fn write_back_refuses_a_member_manifest_that_disappeared() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let root = dir.path().join("Cargo.toml");
        let missing = dir.path().join("missing.toml");
        fs::write(&root, "original").expect("failed to seed the root manifest");
        let inputs = [crate::detect::ManifestInput {
            path: missing.clone(),
            contents: "member original".to_owned(),
        }];

        let error = write_back(&root, "original", &inputs, "replacement").expect_err("an unreadable member manifest is refused");

        assert!(
            error
                .to_string()
                .contains(&format!("failed to re-read {} before writing", missing.display())),
            "unexpected error: {error}"
        );
        assert_eq!(
            fs::read_to_string(&root).expect("failed to read back"),
            "original",
            "the root manifest must not be replaced"
        );
    }
}
