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
use std::process::{Command, ExitCode, Stdio};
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
    wrapper_with(args, |key| env::var_os(key), env::current_exe)
}

fn wrapper_with(
    args: &[OsString],
    environment: impl Fn(&str) -> Option<OsString>,
    current_exe: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<ExitCode> {
    let capture =
        environment(crate::attest::CAPTURE_VAR).into_app_err("compile-evidence wrapper was invoked without a capture directory")?;
    if let Some(rustc) = environment(INNER_COMPILER_VAR) {
        let receipt = environment(INNER_RECEIPT_VAR).into_app_err("missing workspace wrapper receipt path")?;
        fs::File::create_new(receipt).into_app_err("cannot record workspace wrapper forwarding")?;
        let attestation = environment(INNER_ARGUMENTS_VAR).into_app_err("missing wrapper argv attestation")?;
        let attestation = fs::read(attestation).into_app_err("cannot read wrapper argv attestation")?;
        let expected: Vec<OsString> = serde_json::from_slice(&attestation).into_app_err("invalid wrapper argv attestation")?;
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
    let probing = environment(crate::attest::PLATFORM_PROBE_VAR).is_some();
    let effective = if probing {
        arguments.to_vec()
    } else {
        evidence_rustc_args(arguments)
            .into_iter()
            .map(Cow::into_owned)
            .chain([OsString::from("--force-warn"), OsString::from(LINT)])
            .collect()
    };
    if let Some(inner) = environment(INNER_WRAPPER_VAR) {
        let executable = current_exe().into_app_err("cannot resolve compiler attestation executable")?;
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "serializing a Vec<OsString> to JSON cannot fail: serde encodes each OsString as a Unix byte or Windows UTF-16 variant and serde_json only fails on non-string map keys or I/O, so the error arm and its message are unreachable", tag = "equivalent")]
        let expected = serde_json::to_string(&effective).into_app_err("cannot attest workspace wrapper arguments")?;
        let handshake = tempfile::tempdir_in(&capture).into_app_err("cannot create workspace wrapper receipt directory")?;
        // #[gamma::skip(literal.str_to_xyzzy, reason = "the receipt name is only a fresh path inside the private handshake directory; this process hands the same joined path to the inner wrapper and checks that same path, so any non-empty name behaves identically", tag = "equivalent")]
        let receipt = handshake.path().join("forwarded");
        // The argv attestation travels as a file: a single environment value is capped (128 KiB on Linux).
        // #[gamma::skip(literal.str_to_xyzzy, reason = "the attestation name is only a fresh path inside the private handshake directory, distinct from the receipt name; this process writes that joined path and hands the same path to the inner wrapper, so any other non-empty name behaves identically", tag = "equivalent")]
        let arguments = handshake.path().join("arguments");
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "the mutated code is the native file write itself: it creates a fresh name inside the private directory this process created one line earlier, so it can fail only on host resource exhaustion (disk full, quota, I/O error), which no in-process test can induce without a filesystem fault-injection layer; the surrounding handshake (missing, unreadable, invalid and changed attestations, missing receipt) is covered by chained_compiler_invocations_require_a_fresh_receipt_and_an_argument_attestation and outer_compiler_invocations_need_a_compiler_and_a_runnable_inner_wrapper", tag = "native-boundary")]
        fs::write(&arguments, expected).into_app_err("cannot write workspace wrapper argv attestation")?;
        let status = Command::new(&inner)
            .arg(executable)
            .args(effective)
            .env_remove(INNER_WRAPPER_VAR)
            .env(INNER_COMPILER_VAR, rustc)
            .env(INNER_ARGUMENTS_VAR, &arguments)
            .env(INNER_RECEIPT_VAR, &receipt)
            .status()
            .into_app_err("cannot run chained workspace wrapper")?;
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "receipt names an entry directly inside the handshake directory this process just created and still owns, so its existence query cannot fail; only Ok(true) or Ok(false) reach the check, which the replacement passes through unchanged, and the error message is never produced", tag = "equivalent")]
        let forwarded = receipt.try_exists().into_app_err("cannot check workspace wrapper forwarding")?;
        if !forwarded {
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
    crate::attest::run_compiler(command, arguments, Path::new(&capture))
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
