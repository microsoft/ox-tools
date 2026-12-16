// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Compile evidence: which dependencies rustc actually loaded.
//!
//! The tool never parses Rust. It asks rustc, by enabling the
//! `unused_crate_dependencies` lint for its own build and reading the
//! diagnostics cargo forwards as JSON.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::{env, fs};

use ohno::{AppError, IntoAppError};
use toml_edit::DocumentMut;

type Result<T> = std::result::Result<T, AppError>;

/// The diagnostic this tool listens for.
use crate::attest::LINT;

/// Marks an invocation of this binary as Cargo's workspace rustc wrapper.
pub const WRAPPER_VAR: &str = "CARGO_UNUSED_DEPS_RUSTC_WRAPPER";

/// Preserves a caller-provided workspace wrapper behind this tool's wrapper.
pub(super) const INNER_WRAPPER_VAR: &str = "CARGO_UNUSED_DEPS_INNER_RUSTC_WRAPPER";
const INNER_COMPILER_VAR: &str = "CARGO_UNUSED_DEPS_INNER_COMPILER";
const INNER_ARGUMENTS_VAR: &str = "CARGO_UNUSED_DEPS_INNER_ARGUMENTS";
const INNER_RECEIPT_VAR: &str = "CARGO_UNUSED_DEPS_INNER_RECEIPT";

/// Refuse to replace a file-configured workspace wrapper we cannot chain safely.
pub(super) fn ensure_no_configured_workspace_wrapper() -> Result<()> {
    ensure_no_configured_workspace_wrapper_with(env::current_dir(), cargo_config_paths)
}

fn ensure_no_configured_workspace_wrapper_with(
    current_dir: std::io::Result<PathBuf>,
    paths: impl FnOnce(&Path) -> Vec<PathBuf>,
) -> Result<()> {
    let current_dir = current_dir.into_app_err("failed to locate the current directory for Cargo configuration discovery")?;
    for path in paths(&current_dir) {
        if !path.is_file() {
            continue;
        }
        let contents = fs::read_to_string(&path).into_app_err(format!("failed to read Cargo configuration {}", path.display()))?;
        if has_workspace_wrapper_config(&contents).into_app_err(format!("failed to parse Cargo configuration {}", path.display()))? {
            ohno::bail!(
                "{} configures a workspace rustc wrapper; cargo-unused-deps cannot safely interpose without bypassing it",
                path.display()
            );
        }
    }
    Ok(())
}

/// Cargo configuration files read for a command launched from `current_dir`.
fn cargo_config_paths(current_dir: &Path) -> Vec<PathBuf> {
    cargo_config_paths_with(current_dir, cargo_home(current_dir))
}

fn cargo_config_paths_with(current_dir: &Path, home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    current_dir
        .ancestors()
        .map(|ancestor| ancestor.join(".cargo"))
        .chain(home)
        .flat_map(|directory| [directory.join("config.toml"), directory.join("config")])
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

fn cargo_home(current_dir: &Path) -> Option<PathBuf> {
    cargo_home_with(current_dir, |key| env::var_os(key))
}

fn cargo_home_with(current_dir: &Path, lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    cargo_home_in(current_dir, lookup("CARGO_HOME"), lookup("HOME"), lookup("USERPROFILE"))
}

fn cargo_home_in(
    current_dir: &Path,
    cargo_home: Option<OsString>,
    home: Option<OsString>,
    user_profile: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(configured) = cargo_home.filter(|value| !value.is_empty()) {
        let configured = PathBuf::from(configured);
        // #[gamma::skip(cond.always_false, reason = "joining an absolute path replaces the base path, so both branches return configured for absolute paths")]
        return Some(if configured.is_absolute() {
            configured
        } else {
            current_dir.join(configured)
        });
    }

    home.filter(|value| !value.is_empty())
        .or_else(|| user_profile.filter(|value| !value.is_empty()))
        .map(|home| PathBuf::from(home).join(".cargo"))
}

fn has_workspace_wrapper_config(config: &str) -> Result<bool> {
    let document = config.parse::<DocumentMut>()?;
    let build_wrapper = document
        .get("build")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(|build| build.get("rustc-workspace-wrapper").is_some());
    let environment_wrapper = document
        .get("env")
        .and_then(toml_edit::Item::as_table_like)
        .is_some_and(|environment| {
            environment.get("RUSTC_WORKSPACE_WRAPPER").is_some() || environment.get("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER").is_some()
        });
    Ok(build_wrapper || environment_wrapper)
}

/// Run as Cargo's rustc wrapper and make the evidence lint non-overridable.
///
/// Cargo has already resolved config and environment rustflags before invoking
/// the wrapper, so appending here preserves every active flag source. Cargo's
/// outer `RUSTC_WRAPPER`/`CARGO_BUILD_RUSTC_WRAPPER` remains outside this
/// workspace wrapper, while an existing workspace wrapper is chained inside it.
pub fn wrapper(args: &[OsString]) -> Result<ExitCode> {
    if let Some(capture) = env::var_os(crate::attest::CAPTURE_VAR) {
        if let Some(rustc) = env::var_os(INNER_COMPILER_VAR) {
            let receipt = env::var_os(INNER_RECEIPT_VAR).into_app_err("missing workspace wrapper receipt path")?;
            fs::File::create_new(receipt).into_app_err("cannot record workspace wrapper forwarding")?;
            let expected: Vec<OsString> =
                serde_json::from_str(&env::var(INNER_ARGUMENTS_VAR).into_app_err("missing wrapper argv attestation")?)
                    .into_app_err("invalid wrapper argv attestation")?;
            if expected != args {
                ohno::bail!("workspace wrapper changed compiler arguments");
            }
            let mut command = Command::new(rustc);
            command
                .args(args)
                .env_remove(WRAPPER_VAR)
                .env_remove(INNER_COMPILER_VAR)
                .env_remove(INNER_ARGUMENTS_VAR)
                .env_remove(INNER_RECEIPT_VAR)
                .stdin(Stdio::inherit());
            return crate::attest::run_compiler(command, args, Path::new(&capture));
        }
        let (rustc, arguments) = args
            .split_first()
            .into_app_err("rustc wrapper was invoked without a compiler path")?;
        let probing = env::var_os(crate::attest::PLATFORM_PROBE_VAR).is_some();
        let effective = if probing {
            arguments.to_vec()
        } else {
            evidence_rustc_args(arguments)
                .into_iter()
                .map(Cow::into_owned)
                .chain([OsString::from("--force-warn"), OsString::from(LINT)])
                .collect()
        };
        if let Some(inner) = env::var_os(INNER_WRAPPER_VAR) {
            let executable = env::current_exe().into_app_err("cannot resolve compiler attestation executable")?;
            let expected = serde_json::to_string(&effective).into_app_err("cannot attest workspace wrapper arguments")?;
            let handshake = tempfile::tempdir_in(&capture).into_app_err("cannot create workspace wrapper receipt directory")?;
            let receipt = handshake.path().join("forwarded");
            let status = Command::new(&inner)
                .arg(executable)
                .args(effective)
                .env_remove(INNER_WRAPPER_VAR)
                .env(INNER_COMPILER_VAR, rustc)
                .env(INNER_ARGUMENTS_VAR, expected)
                .env(INNER_RECEIPT_VAR, &receipt)
                .status()
                .into_app_err("cannot run chained workspace wrapper")?;
            if !receipt.try_exists().into_app_err("cannot check workspace wrapper forwarding")? {
                ohno::bail!(
                    "workspace rustc wrapper {} did not invoke the supplied compiler; \
                     cargo-unused-deps requires it to forward the compiler and arguments unchanged. \
                     Unset RUSTC_WORKSPACE_WRAPPER or CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER and retry",
                    Path::new(&inner).display()
                );
            }
            return Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
        }
        let mut command = Command::new(rustc);
        command.args(effective).env_remove(WRAPPER_VAR).stdin(Stdio::inherit());
        return crate::attest::run_compiler(command, arguments, Path::new(&capture));
    }
    wrapper_with(args, std::env::var_os(INNER_WRAPPER_VAR), Command::status)
}

fn wrapper_with(
    args: &[OsString],
    inner: Option<OsString>,
    run: impl FnOnce(&mut Command) -> std::io::Result<ExitStatus>,
) -> Result<ExitCode> {
    let (rustc, rustc_args) = args
        .split_first()
        .into_app_err("rustc wrapper was invoked without a compiler path")?;
    let mut command = wrapper_command(inner, rustc);
    command
        .args(evidence_rustc_args(rustc_args))
        .args(["--force-warn", LINT])
        .env_remove(WRAPPER_VAR)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = run(&mut command).into_app_err("failed to run rustc from the compile-evidence wrapper")?;

    Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Remove separate unused-extern notification modes so rustc emits the lint diagnostics consumed by the evidence parser.
fn evidence_rustc_args(args: &[OsString]) -> Vec<Cow<'_, OsStr>> {
    let mut filtered = Vec::with_capacity(args.len());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg != "--json" {
            filtered.extend(evidence_rustc_arg(arg));
            continue;
        }
        let Some(value) = args.next() else {
            filtered.push(Cow::Borrowed(arg.as_os_str()));
            return filtered;
        };
        let Some(options) = value.to_str() else {
            filtered.extend([Cow::Borrowed(arg.as_os_str()), Cow::Borrowed(value.as_os_str())]);
            continue;
        };
        let joined = OsString::from(format!("--json={options}"));
        match evidence_rustc_arg(&joined) {
            Some(Cow::Borrowed(_)) => {
                filtered.extend([Cow::Borrowed(arg.as_os_str()), Cow::Borrowed(value.as_os_str())]);
            }
            Some(Cow::Owned(value)) => filtered.push(Cow::Owned(value)),
            None => {}
        }
    }
    filtered
}

fn evidence_rustc_arg(arg: &OsString) -> Option<Cow<'_, OsStr>> {
    let Some(options) = arg.to_str().and_then(|arg| arg.strip_prefix("--json=")) else {
        return Some(Cow::Borrowed(arg.as_os_str()));
    };
    if !options
        .split(',')
        .any(|option| matches!(option, "unused-externs" | "unused-externs-silent"))
    {
        return (!options.is_empty()).then_some(Cow::Borrowed(arg.as_os_str()));
    }
    let options = options
        .split(',')
        .filter(|option| !matches!(*option, "unused-externs" | "unused-externs-silent"))
        .collect::<Vec<_>>()
        .join(",");
    (!options.is_empty()).then(|| Cow::Owned(format!("--json={options}").into()))
}

/// Construct the wrapper chain before appending rustc's ordinary arguments.
fn wrapper_command(inner: Option<OsString>, rustc: &OsString) -> Command {
    match inner {
        Some(wrapper) => {
            let mut command = Command::new(wrapper);
            command.arg(rustc);
            command
        }
        None => Command::new(rustc),
    }
}

/// Render compiler diagnostics from Cargo's JSON stream alongside Cargo errors.
pub(super) fn failure_diagnostics(stdout: &[u8], stderr: &[u8]) -> String {
    let rendered = String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|message| {
            let diagnostic = message.get("message")?;
            (diagnostic.get("level").and_then(serde_json::Value::as_str) == Some("error"))
                .then(|| diagnostic.get("rendered").and_then(serde_json::Value::as_str).map(str::to_owned))
                .flatten()
        })
        .collect::<String>();
    let cargo_errors = String::from_utf8_lossy(stderr);

    match (rendered.trim(), cargo_errors.trim()) {
        ("", "") => "cargo failed without diagnostics".to_owned(),
        ("", errors) => errors.to_owned(),
        (diagnostics, "") => diagnostics.to_owned(),
        (diagnostics, errors) => format!("{diagnostics}\n{errors}"),
    }
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod campaign_collection_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
