// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

mod baseline;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{env, fs};

use clap::Args as ClapArgs;
use ohno::{AppError, IntoAppError as _, app_err, bail};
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
            // Both paths came from JSON strings in Cargo metadata.
            return Ok("../".repeat(up) + &tail.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"));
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

struct Commands<'a>(&'a dyn Fn(&mut Command) -> io::Result<Output>, Option<PathBuf>);

impl Commands<'_> {
    fn output(&self, command: &mut Command, operation: &str) -> Result<Vec<u8>, AppError> {
        let result = (self.0)(command).into_app_err(operation)?;
        if !result.status.success() {
            bail!(
                "{operation}: {}: {}",
                result.status,
                String::from_utf8_lossy(&result.stderr).trim_end()
            );
        }
        Ok(result.stdout)
    }

    fn output_line(&self, command: &mut Command, operation: &str) -> Result<String, AppError> {
        // #[gamma::skip(collection.reverse_array, reason = "The trim pattern is a set of line-ending characters; its order has no effect.")]
        Ok(String::from_utf8(self.output(command, operation)?)?
            .trim_end_matches(['\n', '\r'])
            .to_owned())
    }

    fn metadata(&self, toolchain: &str, directory: &Path, manifest: Option<&Path>) -> Result<Metadata, AppError> {
        let mut cargo = Command::new("cargo");
        cargo.current_dir(directory).env("RUSTUP_TOOLCHAIN", toolchain);
        if let Some(home) = &self.1 {
            cargo.env("CARGO_HOME", home);
        }
        cargo.args(["metadata", "--no-deps", "--format-version", "1", "--locked"]);
        if let Some(manifest) = manifest {
            cargo.arg("--manifest-path").arg(manifest);
        }
        let bytes = self.output(&mut cargo, &format!("Reading Cargo metadata in {}", directory.display()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn cargo_home(inherited: Option<PathBuf>, absolute: impl FnOnce(PathBuf) -> io::Result<PathBuf>) -> Result<Option<PathBuf>, AppError> {
    inherited
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| if home.is_absolute() { Ok(home) } else { absolute(home) })
        .transpose()
        .into_app_err("Resolving CARGO_HOME from the invocation directory")
}

// #[gamma::skip(all, tag = "native-boundary", reason = "Only connects discovery to the host process, filesystem, environment and stdout.")]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn run(args: &Args) -> Result<(), AppError> {
    let home = cargo_home(env::var_os("CARGO_HOME").map(PathBuf::from), std::path::absolute)?;
    discover(
        args,
        &Commands(&Command::output, home),
        env::var,
        &crate::scratch_parent(None, env::var_os).unwrap_or_else(env::temp_dir),
        |path| fs::symlink_metadata(path).map(|_| ()),
        io::stdout().lock(),
    )
}

fn discover(
    args: &Args,
    commands: &Commands<'_>,
    env: impl Fn(&'static str) -> Result<String, env::VarError>,
    scratch_parent: &Path,
    inspect: impl FnOnce(&Path) -> io::Result<()>,
    mut stdout: impl Write,
) -> Result<(), AppError> {
    let base = baseline::resolve(args.base.as_deref(), env, commands)?;
    let commit = commands.output_line(
        Command::new("git").args(["rev-parse", "--verify", "--end-of-options", &format!("{base}^{{commit}}")]),
        &format!("Resolving baseline '{base}' (fetch its history or specify --base)"),
    )?;
    let repository = commands.output_line(Command::new("git").args(["rev-parse", "--show-toplevel"]), "Locating Git checkout")?;
    let toolchain = commands.output_line(
        Command::new("rustc").args(["--print", "sysroot"]),
        "Locating current Rust toolchain",
    )?;
    let current = commands.metadata(&toolchain, Path::new("."), None)?;
    let relative_root = current.workspace_root.strip_prefix(&repository).map_err(|error| {
        app_err!(
            "Workspace {} must be inside Git checkout {repository}: {error}",
            current.workspace_root.display()
        )
    })?;
    let old = baseline::read(commands, &commit, relative_root, &toolchain, scratch_parent, inspect)?;
    let candidates = select(&current, old.as_ref(), &base)?;
    let write = |mut out: &mut dyn Write| -> io::Result<()> {
        serde_json::to_writer_pretty(&mut out, &candidates)?;
        out.write_all(b"\n")
    };
    if let Some(path) = &args.output {
        write_report(path, write)
    } else {
        Ok(write(&mut stdout)?)
    }
}

fn report_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn stage_report(path: &Path) -> io::Result<tempfile::NamedTempFile> {
    let parent = report_parent(path);
    fs::create_dir_all(parent)?;
    tempfile::NamedTempFile::new_in(parent)
}

fn write_report(path: &Path, write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<(), AppError> {
    let mut file = stage_report(path).into_app_err_with(|| format!("Staging candidate report {}", path.display()))?;
    write(file.as_file_mut()).into_app_err_with(|| format!("Writing candidate report {}", path.display()))?;
    file.persist(path)
        .map_err(io::Error::from)
        .into_app_err_with(|| format!("Replacing candidate report {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests;
