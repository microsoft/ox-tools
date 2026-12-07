// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod baseline;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args as ClapArgs;
use ohno::{AppError, app_err, bail};
use semver::Version;
use serde::{Deserialize, Serialize};

#[derive(ClapArgs)]
pub(super) struct Args {
    /// Compare with this Git revision instead of the PR target or default branch.
    #[arg(long, value_name = "REV")]
    pub(super) base: Option<String>,
    /// Write the complete JSON report here instead of stdout.
    #[arg(long, value_name = "FILE")]
    pub(super) output: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Metadata {
    workspace_root: PathBuf,
    workspace_members: BTreeSet<String>,
    packages: Vec<Package>,
}

impl Metadata {
    fn members(&self) -> impl Iterator<Item = &Package> {
        self.packages.iter().filter(|p| self.workspace_members.contains(&p.id))
    }
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: Version,
    manifest_path: PathBuf,
    publish: Option<Vec<String>>,
}

#[derive(Serialize)]
struct Candidate<'a> {
    name: &'a str,
    manifest_path: String,
    old_version: Option<&'a Version>,
    new_version: &'a Version,
    classification: Classification,
}

#[derive(Serialize, Debug, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Classification {
    New,
    Compatible,
    Breaking,
}

fn classify(name: &str, old: Option<&Version>, new: &Version, base: &str) -> Result<Option<Classification>, AppError> {
    let Some(old) = old else {
        return Ok(Some(Classification::New));
    };
    match new.cmp_precedence(old) {
        Ordering::Equal => Ok(None),
        _ if !old.pre.is_empty() || !new.pre.is_empty() => Ok(Some(Classification::Breaking)),
        Ordering::Less => bail!(
            "Package '{name}' decreases from {old} to {new} against baseline '{base}'. Increase the version or choose the intended --base."
        ),
        Ordering::Greater if new.major != old.major || (old.major == 0 && (new.minor != old.minor || old.minor == 0)) => {
            Ok(Some(Classification::Breaking))
        }
        Ordering::Greater => Ok(Some(Classification::Compatible)),
    }
}

fn relative_manifest(root: &Path, manifest: &Path) -> Result<String, AppError> {
    // Cargo also allows workspace members in sibling directories.
    for (up, ancestor) in root.ancestors().enumerate() {
        if let Ok(tail) = manifest.strip_prefix(ancestor) {
            let tail = tail
                .to_str()
                .ok_or_else(|| app_err!("Non-UTF-8 manifest path: {}", manifest.display()))?;
            return Ok("../".repeat(up) + &tail.replace(std::path::MAIN_SEPARATOR, "/"));
        }
    }
    bail!("Cannot express manifest {} relative to {}", manifest.display(), root.display())
}

fn select<'a>(current: &'a Metadata, baseline: Option<&'a Metadata>, base: &str) -> Result<Vec<Candidate<'a>>, AppError> {
    let old: BTreeMap<_, _> = baseline
        .into_iter()
        .flat_map(Metadata::members)
        .map(|p| (&p.name, &p.version))
        .collect();
    let mut candidates = Vec::new();
    for package in current.members().filter(|p| !p.publish.as_ref().is_some_and(Vec::is_empty)) {
        let old_version = old.get(&package.name).copied();
        if let Some(classification) = classify(&package.name, old_version, &package.version, base)? {
            candidates.push(Candidate {
                name: &package.name,
                manifest_path: relative_manifest(&current.workspace_root, &package.manifest_path)?,
                old_version,
                new_version: &package.version,
                classification,
            });
        }
    }
    Ok(candidates)
}

fn output(command: &mut Command, operation: &str) -> Result<Vec<u8>, AppError> {
    let result = command.output().map_err(|error| app_err!("{operation}: {error}"))?;
    if !result.status.success() {
        bail!(
            "{operation}: {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim_end()
        );
    }
    Ok(result.stdout)
}

fn output_line(command: &mut Command, operation: &str) -> Result<String, AppError> {
    Ok(String::from_utf8(output(command, operation)?)?
        .trim_end_matches(['\n', '\r'])
        .to_owned())
}

fn metadata(toolchain: &str, directory: &Path, manifest: Option<&Path>) -> Result<Metadata, AppError> {
    let mut cargo = Command::new("cargo");
    cargo.current_dir(directory).env("RUSTUP_TOOLCHAIN", toolchain);
    cargo.args(["metadata", "--no-deps", "--format-version", "1", "--locked"]);
    if let Some(manifest) = manifest {
        cargo.arg("--manifest-path").arg(manifest);
    }
    let bytes = output(&mut cargo, &format!("Reading Cargo metadata in {}", directory.display()))?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn run(args: &Args) -> Result<(), AppError> {
    let base = baseline::resolve(args.base.as_deref())?;
    let commit = output_line(
        Command::new("git").args(["rev-parse", "--verify", "--end-of-options", &format!("{base}^{{commit}}")]),
        &format!("Resolving baseline '{base}' (fetch its history or specify --base)"),
    )?;
    let repository = output_line(Command::new("git").args(["rev-parse", "--show-toplevel"]), "Locating Git checkout")?;
    let toolchain = output_line(
        Command::new("rustc").args(["--print", "sysroot"]),
        "Locating current Rust toolchain",
    )?;
    let current = metadata(&toolchain, Path::new("."), None)?;
    let relative_root = current.workspace_root.strip_prefix(&repository).map_err(|error| {
        app_err!(
            "Workspace {} must be inside Git checkout {repository}: {error}",
            current.workspace_root.display()
        )
    })?;
    let old = baseline::read(&commit, relative_root, &toolchain)?;
    let candidates = select(&current, old.as_ref(), &base)?;
    let mut report = serde_json::to_vec_pretty(&candidates)?;
    report.push(b'\n');
    if let Some(path) = &args.output {
        write_report(path, &report).map_err(|error| app_err!("Writing candidate report {}: {error}", path.display()))?;
    } else {
        io::stdout().lock().write_all(&report)?;
    }
    Ok(())
}

fn write_report(path: &Path, report: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(report)?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests;
