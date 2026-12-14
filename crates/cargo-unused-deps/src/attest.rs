// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Local compiler records. Paths and argv in this module never enter a portable leg.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use ohno::IntoAppError;
use serde::{Deserialize, Serialize};

use crate::Result;

pub(super) const CAPTURE_VAR: &str = "CARGO_UNUSED_DEPS_RUSTC_RECORDS";
pub(super) const LINT: &str = "unused_crate_dependencies";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Invocation {
    pub manifest_dir: PathBuf,
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub outputs: BTreeSet<PathBuf>,
    pub unused: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Extern {
    pub path: Option<PathBuf>,
    pub modifiers: BTreeSet<String>,
}

/// Read options in both rustc spellings, keeping the values verbatim.
pub(super) fn values<'a>(args: &'a [String], option: &str) -> Result<Vec<&'a str>> {
    let mut values: Vec<&str> = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == option {
            values.push(args.next().ok_or_else(|| ohno::app_err!("compiler option {option} has no value"))?);
        } else if let Some(value) = arg.strip_prefix(option).and_then(|suffix| suffix.strip_prefix('=')) {
            values.push(value);
        }
    }
    Ok(values)
}

pub(super) fn externs(args: &[String]) -> Result<BTreeMap<String, Extern>> {
    let mut externs = BTreeMap::new();
    for spec in values(args, "--extern")? {
        let (slot, path) = spec
            .split_once('=')
            .map_or((spec, None), |(slot, path)| (slot, Some(PathBuf::from(path))));
        let (options, alias) = slot.split_once(':').unwrap_or(("", slot));
        if !identifier(alias) || path.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
            ohno::bail!("malformed compiler extern slot {slot:?}");
        }
        let mut modifiers = BTreeSet::new();
        for option in options.split(',').filter(|option| !option.is_empty()) {
            if !matches!(option, "priv" | "noprelude" | "nounused" | "force") || !modifiers.insert(option.to_owned()) {
                ohno::bail!("unsupported extern modifier {option:?} on {alias}");
            }
        }
        if externs.insert(alias.to_owned(), Extern { path, modifiers }).is_some() {
            ohno::bail!("multiple compiler extern slots named {alias}");
        }
    }
    Ok(externs)
}

fn identifier(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
}

pub(super) fn diagnostic_stream(stderr: &[u8]) -> Result<(BTreeSet<PathBuf>, BTreeSet<String>)> {
    let mut artifacts = BTreeSet::new();
    let mut unused = BTreeSet::new();
    let mut forced = false;
    for line in std::str::from_utf8(stderr).into_app_err("rustc diagnostics are not UTF-8")?.lines() {
        let message: serde_json::Value = serde_json::from_str(line).into_app_err("invalid rustc JSON diagnostic stream")?;
        match message["$message_type"].as_str() {
            Some("artifact") => {
                let path = message["artifact"]
                    .as_str()
                    .ok_or_else(|| ohno::app_err!("rustc artifact message did not identify its output"))?;
                artifacts.insert(PathBuf::from(path));
            }
            Some("diagnostic") if message["code"]["code"].as_str() == Some(LINT) => {
                let Some((alias, consumer)) = message["message"]
                    .as_str()
                    .and_then(|text| text.strip_prefix("extern crate `"))
                    .and_then(|text| text.split_once("` is unused in crate `"))
                    .and_then(|(alias, consumer)| consumer.strip_suffix('`').map(|consumer| (alias, consumer)))
                else {
                    ohno::bail!("unsupported {LINT} diagnostic message");
                };
                forced |= message["children"].as_array().is_some_and(|children| {
                    children.iter().any(|child| {
                        child["level"] == "note"
                            && child["message"] == "requested on the command line with `--force-warn unused-crate-dependencies`"
                    })
                });
                if message["level"] != "warning" || !identifier(alias) || !identifier(consumer) || !unused.insert(alias.into()) {
                    ohno::bail!("invalid {LINT} diagnostic for {alias}");
                }
            }
            Some("diagnostic")
                if message["code"]["code"] == "unknown_lints"
                    && message["message"]
                        .as_str()
                        .is_some_and(|message| message.contains(LINT) || message.contains("unused-crate-dependencies")) =>
            {
                ohno::bail!("the selected rustc did not recognize {LINT}");
            }
            Some("diagnostic" | "future_incompat") => {}
            _ => ohno::bail!("unsupported message in rustc diagnostic stream"),
        }
        if !unused.is_empty() && !forced {
            ohno::bail!("missing forced-lint diagnostic attestation for {LINT}");
        }
    }
    Ok((artifacts, unused))
}

pub(super) fn run_compiler(mut command: Command, arguments: &[OsString], capture: &Path) -> Result<ExitCode> {
    let output = command.output().into_app_err("failed to run rustc for compiler attestation")?;
    std::io::stdout()
        .write_all(&output.stdout)
        .into_app_err("failed to forward rustc stdout")?;
    std::io::stderr()
        .write_all(&output.stderr)
        .into_app_err("failed to forward rustc stderr")?;
    if !output.status.success() {
        return Ok(ExitCode::FAILURE);
    }

    let args: Vec<String> = arguments
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| ohno::app_err!("non-Unicode rustc argument"))
        })
        .collect::<Result<_>>()?;
    if args.iter().any(|arg| arg == "--print" || arg.starts_with("--print=")) || values(&args, "--crate-name")?.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    if args.iter().any(|arg| arg.starts_with('@')) {
        ohno::bail!("opaque rustc response file in Cargo compiler invocation");
    }
    let (outputs, unused) = diagnostic_stream(&output.stderr)?;
    let externs = externs(&args)?;
    if outputs.is_empty() || unused.iter().any(|alias| !externs.contains_key(alias)) {
        ohno::bail!("rustc compilation lacks an output attestation or reported an unbound extern");
    }
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| ohno::app_err!("rustc compilation is missing CARGO_MANIFEST_DIR"))?;
    let cwd = std::env::current_dir().into_app_err("cannot resolve compiler working directory")?;
    let record = Invocation {
        manifest_dir,
        cwd,
        args,
        outputs,
        unused,
    };
    let file = tempfile::Builder::new()
        .prefix("rustc-")
        .tempfile_in(capture)
        .into_app_err("cannot create compiler attestation")?;
    serde_json::to_writer(file.as_file(), &record).into_app_err("cannot write compiler attestation")?;
    file.keep().into_app_err("cannot retain completed compiler attestation")?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_only_forced_lint_with_supported_shape() {
        let message = serde_json::json!({
            "$message_type": "diagnostic",
            "level": "warning",
            "code": {"code": LINT},
            "message": "extern crate `alias` is unused in crate `consumer`",
            "children": [{
                "level": "note",
                "message": "requested on the command line with `--force-warn unused-crate-dependencies`"
            }]
        });
        assert_eq!(
            diagnostic_stream(message.to_string().as_bytes()).unwrap().1,
            BTreeSet::from(["alias".to_owned()])
        );
        for (field, value, expected) in [
            (
                "message",
                "unrecognized warning",
                "unsupported unused_crate_dependencies diagnostic message",
            ),
            ("level", "error", "invalid unused_crate_dependencies diagnostic for alias"),
        ] {
            let mut malformed = message.clone();
            malformed[field] = value.into();
            let error = diagnostic_stream(malformed.to_string().as_bytes()).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let error = diagnostic_stream(b"{\"$message_type\":").unwrap_err();
        assert!(error.to_string().contains("invalid rustc JSON diagnostic stream"), "{error}");
    }

    #[test]
    fn distinguishes_plain_and_exempt_externs_and_rejects_duplicate_slots() {
        let mut args = ["--extern=alias=first", "--extern", "nounused:owner=second"]
            .map(str::to_owned)
            .to_vec();
        let slots = externs(&args).unwrap();
        assert!(slots["alias"].modifiers.is_empty());
        assert!(slots["owner"].modifiers.contains("nounused"));
        args.push("--extern=alias=other".into());
        let error = externs(&args).unwrap_err();
        assert!(error.to_string().contains("multiple compiler extern slots named alias"), "{error}");
    }
}
