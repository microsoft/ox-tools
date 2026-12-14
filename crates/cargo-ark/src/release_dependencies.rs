// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use flate2::read::GzDecoder;
use serde_json::Value;
use tar::Archive;
use toml_edit::{DocumentMut, value};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A validated set of release candidates.
#[derive(Debug)]
pub struct Candidates {
    packages: BTreeMap<String, String>,
}

impl Candidates {
    /// Parses and validates a candidate report.
    ///
    /// Identical entries count as one candidate. The report is rejected if one
    /// package name is associated with more than one version.
    ///
    /// # Errors
    ///
    /// Returns an error if the JSON is invalid, the required fields are not
    /// strings, or one package is reported with conflicting versions.
    pub fn from_report(report: &str) -> Result<Self> {
        let report: Vec<Value> = serde_json::from_str(report)?;
        let mut packages = BTreeMap::new();
        for candidate in report {
            let name = candidate["name"].as_str().ok_or("candidate is missing its name")?;
            let version = candidate["new_version"].as_str().ok_or("candidate is missing its version")?;
            if let Some(reported_version) = packages.insert(name.to_owned(), version.to_owned())
                && reported_version != version
            {
                return Err(format!("report lists two versions for `{name}`: `{reported_version}` and `{version}`; keep one").into());
            }
        }
        Ok(Self { packages })
    }

    /// Reports whether the candidate set contains no packages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }
}

/// Validates release candidates by packaging and testing their archives.
///
/// The named `registry` is passed to `cargo package --registry` and is the
/// only dependency source patched with candidate archives during testing.
///
/// The check consumes `cargo` and uses its scratch directory. An empty
/// candidate set succeeds without launching Cargo; callers can skip preparing
/// `cargo` in that case.
///
/// # Errors
///
/// Returns an error if scratch cannot be used, Cargo rejects the registry or
/// packaging otherwise fails, an archive is missing or cannot be extracted, or
/// a shipped test fails.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Taking ownership keeps the invoker and its scratch directory single-use."
)]
pub fn check(candidates: Candidates, registry: &str, cargo: CargoInvoker) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }

    let archives = package_candidates(&cargo, registry, &candidates.packages)?;
    validate_packages(&cargo, registry, &archives, candidates.packages)
}

fn package_candidates(cargo: &CargoInvoker, registry: &str, candidates: &BTreeMap<String, String>) -> Result<PathBuf> {
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "Both Cargo and archive lookup use this private directory under fresh scratch; neither replacement collides with other scratch paths.")]
    let artifacts = cargo.scratch.path().join("artifacts");
    let mut package = cargo.package_command(registry, candidates);
    run(&mut package, "cargo package for release candidates", cargo.run_status)?;
    Ok(artifacts.join("package"))
}

fn validate_packages(cargo: &CargoInvoker, registry: &str, archives: &Path, candidates: BTreeMap<String, String>) -> Result<()> {
    let sources = unpack_candidates(archives, cargo.scratch.path(), candidates)?;
    test_archives(cargo, registry, &sources)
}

fn unpack_candidates(archives: &Path, scratch: &Path, candidates: BTreeMap<String, String>) -> Result<BTreeMap<String, PathBuf>> {
    let mut sources = BTreeMap::new();
    for (index, (name, version)) in candidates.into_iter().enumerate() {
        let stem = format!("{name}-{version}");
        let archive = archives.join(format!("{stem}.crate"));
        // Separate parents keep a sibling's files out of the original relative layout.
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "The numbered parents remain separate, under fresh scratch, and the same paths are used for extraction and testing.")]
        let destination = scratch.join("sources").join(index.to_string());
        File::open(&archive)
            .and_then(|file| Archive::new(GzDecoder::new(file)).unpack(&destination))
            .map_err(|error| format!("extracting {}: {error}", archive.display()))?;
        sources.insert(name, destination.join(stem));
    }
    Ok(sources)
}

fn test_archives(cargo: &CargoInvoker, registry: &str, sources: &BTreeMap<String, PathBuf>) -> Result<()> {
    // #[gamma::skip(literal.str_to_xyzzy, reason = "The same private file is written and passed to Cargo by explicit --config path.")]
    let patch = cargo.scratch.path().join("candidates.toml");
    fs::write(&patch, patch_config(registry, sources)?.to_string())?;
    for (name, source) in sources {
        let manifest = source.join("Cargo.toml");
        for feature_flag in ARCHIVE_FEATURE_MODES {
            let mode = feature_flag.unwrap_or("(default features)");
            run(
                &mut archive_test_command(cargo, &patch, &manifest, feature_flag),
                &format!("{name}: cargo test {mode} from package archive"),
                cargo.run_status,
            )?;
        }
    }
    Ok(())
}

const ARCHIVE_FEATURE_MODES: [Option<&str>; 3] = [Some("--all-features"), Some("--no-default-features"), None];

fn archive_test_command(cargo: &CargoInvoker, patch: &Path, manifest: &Path, feature_flag: Option<&str>) -> Command {
    let mut command = cargo.archive_command(patch);
    command.arg("test").args(feature_flag).arg("--manifest-path").arg(manifest);
    command
}

fn patch_config(registry: &str, sources: &BTreeMap<String, PathBuf>) -> Result<DocumentMut> {
    let mut config = DocumentMut::new();
    for (name, source) in sources {
        let path = source.to_str().ok_or("candidate archive path must be UTF-8")?;
        config["patch"][registry][name.as_str()]["path"] = value(path);
    }
    Ok(config)
}

/// Configures Cargo commands for one release-dependency check.
///
/// Each instance owns a scratch directory and can be passed to [`check`]
/// only once. This prevents another check from reusing that directory.
#[derive(Debug)]
pub struct CargoInvoker {
    root: PathBuf,
    child_env: BTreeMap<OsString, OsString>,
    scratch: tempfile::TempDir,
    run_status: RunStatus,
}

type RunStatus = fn(&mut Command) -> io::Result<ExitStatus>;

const CARGO_HOME: &str = "CARGO_HOME";

impl CargoInvoker {
    /// Prepares Cargo for a known workspace without launching any processes.
    ///
    /// Cargo runs from `workspace_root` with the supplied child environment
    /// overrides and the caller's selected toolchain. A relative `CARGO_HOME`
    /// is resolved against `workspace_root` so it still identifies the same
    /// directory in shipped tests. An explicit override, even empty, takes
    /// precedence over the inherited environment.
    /// `temp_dir`, when present, selects the existing parent of the private
    /// scratch directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the root, `CARGO_HOME`, or scratch parent cannot
    /// be resolved, the scratch parent is the workspace or inside it, or
    /// scratch cannot be created in the selected parent.
    pub fn new(workspace_root: &Path, mut child_env: BTreeMap<OsString, OsString>, temp_dir: Option<&Path>) -> Result<Self> {
        let root = workspace_root.canonicalize()?;
        resolve_cargo_home(&root, &mut child_env, std::env::var_os(CARGO_HOME))?;
        let temporary = temp_dir.map_or_else(std::env::temp_dir, Path::to_path_buf);
        let scratch_error = |error| format!("preparing release scratch directory in {}: {error}", temporary.display());
        let parent = temporary.canonicalize().map_err(scratch_error)?;
        if parent.starts_with(&root) {
            return Err("select a temporary directory outside the source workspace".into());
        }
        let scratch = tempfile::tempdir_in(parent).map_err(scratch_error)?;
        Ok(Self {
            root,
            child_env,
            scratch,
            run_status: Command::status,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new("cargo");
        // #[gamma::skip(literal.str_to_xyzzy, reason = "Renaming the private build subdirectory leaves Cargo's output isolated in scratch.")]
        let build = self.scratch.path().join("build");
        command
            // Cargo loads configuration from this directory, not from --manifest-path.
            .current_dir(&self.root)
            .envs(&self.child_env)
            .env("CARGO_BUILD_BUILD_DIR", build);
        command
    }

    fn package_command(&self, registry: &str, candidates: &BTreeMap<String, String>) -> Command {
        let artifacts = self.scratch.path().join("artifacts");
        let mut command = self.command();
        command.args(["package", "--allow-dirty", "--target-dir"]).arg(&artifacts);
        command.args(["--registry", registry]);
        for (name, version) in candidates {
            command.arg("--package").arg(format!("{name}@{version}"));
        }
        command
    }

    fn archive_command(&self, patch: &Path) -> Command {
        let mut command = self.command();
        // #[gamma::skip(literal.str_to_xyzzy, reason = "Renaming the private target subdirectory leaves Cargo's output isolated in scratch.")]
        let target = self.scratch.path().join("target");
        command.env("CARGO_TARGET_DIR", target).arg("--config").arg(patch);
        command
    }
}

fn resolve_cargo_home(root: &Path, child_env: &mut BTreeMap<OsString, OsString>, inherited: Option<OsString>) -> io::Result<()> {
    if let Some(home) = child_env.remove(OsStr::new(CARGO_HOME)).or(inherited) {
        let home = if home.is_empty() || Path::new(&home).is_absolute() {
            home
        } else {
            std::path::absolute(root.join(home))?.into_os_string()
        };
        child_env.insert(CARGO_HOME.into(), home);
    }
    Ok(())
}

fn run(command: &mut Command, operation: &str, run_status: impl FnOnce(&mut Command) -> io::Result<ExitStatus>) -> Result<()> {
    let status = run_status(command)?;
    if !status.success() {
        return Err(format!("{operation} failed ({status})").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
