// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Local compiler records. Paths and argv in this module never enter a portable leg.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use ohno::IntoAppError;
use serde::{Deserialize, Serialize};

use crate::Result;

pub(super) const CAPTURE_VAR: &str = "CARGO_UNUSED_DEPS_RUSTC_RECORDS";
pub(super) const PLATFORM_PROBE_VAR: &str = "CARGO_UNUSED_DEPS_PLATFORM_PROBES";
pub(super) const SOURCE_PROBE_VAR: &str = "CARGO_UNUSED_DEPS_SOURCE_PROBES";
pub(super) const LINT: &str = "unused_crate_dependencies";
pub(super) const ENVIRONMENT_REJECTED: &str =
    "strict source evidence rejects unsupported, malformed, or conflicting rustc environment dependencies";

#[derive(Deserialize, Serialize)]
pub(super) enum PlatformProbe {
    Host(String),
    Cfg { target: Option<String>, lines: Vec<String> },
}

fn record_probe(args: &[String], stdout: &[u8], stderr: &[u8], path: &Path) -> Result<()> {
    let output = || std::str::from_utf8(stdout).into_app_err("Cargo compiler probe response is not UTF-8");
    let record = if args == ["-vV"] {
        let output = output()?;
        let hosts: Vec<_> = output.lines().filter_map(|line| line.strip_prefix("host: ")).collect();
        let [host] = hosts.as_slice() else {
            ohno::bail!("Cargo compiler identity probe did not identify one host");
        };
        if host.is_empty() || !host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) {
            ohno::bail!("Cargo compiler identity probe reported an invalid host tuple");
        }
        PlatformProbe::Host((*host).to_owned())
    } else if values(args, "--crate-name")? == ["___"] && values(args, "--print")?.contains(&"cfg") {
        if args.first().is_none_or(|first| first != "-")
            || values(args, "--print")? != ["file-names", "sysroot", "split-debuginfo", "crate-name", "cfg"]
        {
            ohno::bail!("unsupported Cargo target-info probe arguments");
        }
        let targets = values(args, "--target")?;
        let target = match targets.as_slice() {
            [] => None,
            [target] => crate::edges::platform_key(Some(target))?,
            _ => ohno::bail!("Cargo target-info probe supplied multiple --target options"),
        };
        let lines = target_probe_cfg(&values(args, "--crate-type")?, output()?, stderr)?;
        PlatformProbe::Cfg { target, lines }
    } else {
        return Ok(());
    };
    let mut bytes = serde_json::to_vec(&record).into_app_err("cannot encode Cargo compiler probe")?;
    bytes.push(b'\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(&bytes))
        .into_app_err("cannot retain Cargo compiler platform probe")
}

fn target_probe_cfg(crate_types: &[&str], stdout: &str, stderr: &[u8]) -> Result<Vec<String>> {
    let stderr = std::str::from_utf8(stderr).into_app_err("Cargo target-info probe diagnostics are not UTF-8")?;
    let mut lines = stdout.lines();
    // Cargo consumes a filename for each supported crate type before the sysroot. On Unix
    // the bin filename can itself be `___`, so it is not the delimiter after the split debug info.
    for crate_type in crate_types {
        let diagnostic = format!("crate type `{crate_type}`");
        let unsupported = stderr
            .lines()
            .any(|line| (line.contains("unsupported crate type") || line.contains("unknown crate type")) && line.contains(&diagnostic));
        if !unsupported && !lines.next().is_some_and(|line| line.contains("___")) {
            ohno::bail!("Cargo target-info probe response is missing a filename for crate type {crate_type}");
        }
    }
    if lines.next().is_none_or(str::is_empty) {
        ohno::bail!("Cargo target-info probe response is missing its sysroot");
    }
    if !lines.by_ref().any(|line| line == "___") {
        ohno::bail!("Cargo target-info probe response is missing its crate-name delimiter");
    }
    // Cargo 0.97 excludes the probe's own proc-macro crate type from platform cfg.
    let cfg: Vec<_> = lines.filter(|line| *line != "proc_macro").map(str::to_owned).collect();
    crate::audit::parse_probe_cfg(&cfg)?;
    Ok(cfg)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Invocation {
    pub manifest_dir: PathBuf,
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub outputs: BTreeSet<PathBuf>,
    pub unused: BTreeSet<String>,
    pub dep_info: Option<DepInfo>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DepInfo {
    output: PathBuf,
    text: String,
}

impl DepInfo {
    pub(super) fn read(outputs: &[PathBuf], cwd: &Path) -> Result<Self> {
        let [output] = outputs else {
            ohno::bail!("expected exactly one rustc dep-info artifact notification, got {}", outputs.len());
        };
        let path = cwd.join(output);
        let text = std::fs::read_to_string(&path).into_app_err(format!("cannot read rustc dep-info {}", path.display()))?;
        environment_dependencies(&text)?;
        Ok(Self {
            output: output.clone(),
            text,
        })
    }

    pub(super) fn prerequisites(&self, cwd: &Path, primary: Option<&Path>) -> Result<BTreeSet<PathBuf>> {
        let rules = dep_info_rules(ValidatedDepInfo::parse(&self.text)?)?;
        let source_rule = rules
            .iter()
            .filter(|(output, _)| dunce::simplified(&cwd.join(output)) == dunce::simplified(&cwd.join(&self.output)))
            .collect::<Vec<_>>();
        let [(_, prerequisites)] = source_rule.as_slice() else {
            ohno::bail!("missing or ambiguous rule for rustc dep-info output {}", self.output.display());
        };
        if let Some(primary) = primary {
            let primary = crate::audit::lexical_absolute(&cwd.join(primary))?;
            if !prerequisites
                .iter()
                .any(|path| crate::audit::lexical_absolute(&cwd.join(path)).is_ok_and(|path| path == primary))
            {
                ohno::bail!("rustc dep-info does not identify primary input {}", primary.display());
            }
        }
        Ok(rules.into_iter().flat_map(|(_, paths)| paths).map(|path| cwd.join(path)).collect())
    }

    pub(super) fn verify_environment(&self, package: &cargo_metadata::Package) -> Result<bool> {
        let dependencies = environment_dependencies(&self.text)?;
        let uses_environment = !dependencies.is_empty();
        let version = package.version.to_string();
        for (key, value) in dependencies {
            let (name, expected) = match key {
                EnvKey::Name => ("CARGO_PKG_NAME", package.name.as_str()),
                EnvKey::Version => ("CARGO_PKG_VERSION", version.as_str()),
            };
            if value.as_deref() != Some(expected) {
                ohno::bail!("rustc environment dependency {name} does not match locked Cargo package metadata");
            }
        }
        Ok(uses_environment)
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EnvKey {
    Name,
    Version,
}

impl EnvKey {
    fn parse(key: &str) -> Result<Self> {
        match key {
            "CARGO_PKG_NAME" => Ok(Self::Name),
            "CARGO_PKG_VERSION" => Ok(Self::Version),
            _ => ohno::bail!("{ENVIRONMENT_REJECTED}"),
        }
    }
}

fn environment_dependencies(text: &str) -> Result<BTreeMap<EnvKey, Option<String>>> {
    let mut dependencies = BTreeMap::new();
    let mut continued = false;
    for line in text.lines() {
        let Some(record) = line.strip_prefix("# env-dep") else {
            continued = line.ends_with('\\');
            continue;
        };
        if continued {
            ohno::bail!("{ENVIRONMENT_REJECTED}");
        }
        let record = record.strip_prefix(':').ok_or_else(|| ohno::app_err!("{ENVIRONMENT_REJECTED}"))?;
        let mut chars = record.char_indices();
        let mut assignment = None;
        while let Some((index, ch)) = chars.next() {
            match ch {
                '\\' => {
                    chars.next();
                }
                '=' => {
                    assignment = Some(index);
                    break;
                }
                _ => {}
            }
        }
        let key = EnvKey::parse(assignment.map_or(record, |index| &record[..index]))?;
        let value = assignment.map(|index| decode_environment_value(&record[index + 1..])).transpose()?;
        if let Some(prior) = dependencies.get(&key) {
            if *prior != value {
                ohno::bail!("{ENVIRONMENT_REJECTED}");
            }
        } else {
            dependencies.insert(key, value);
        }
    }
    Ok(dependencies)
}

fn decode_environment_value(encoded: &str) -> Result<String> {
    let mut decoded = String::new();
    let mut chars = encoded.chars();
    while let Some(ch) = chars.next() {
        decoded.push(match ch {
            // rustc escapes only backslash, LF and CR; '=' in a value is literal.
            '\\' => match chars.next() {
                Some('\\') => '\\',
                Some('n') => '\n',
                Some('r') => '\r',
                _ => ohno::bail!("{ENVIRONMENT_REJECTED}"),
            },
            '\0' | '\r' => ohno::bail!("{ENVIRONMENT_REJECTED}"),
            ch => ch,
        });
    }
    Ok(decoded)
}

struct ValidatedDepInfo<'a>(&'a str);

impl<'a> ValidatedDepInfo<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        environment_dependencies(text)?;
        Ok(Self(text))
    }
}

fn dep_info_rules(ValidatedDepInfo(text): ValidatedDepInfo<'_>) -> Result<Vec<(PathBuf, Vec<PathBuf>)>> {
    let mut rules = Vec::new();
    let mut logical = String::new();
    for line in text.lines() {
        if line.starts_with("# env-dep:") {
            continue;
        }
        if logical.is_empty() && line.trim().is_empty() {
            continue;
        }
        if let Some(line) = line.strip_suffix('\\') {
            logical.push_str(line);
            logical.push(' ');
            continue;
        }
        logical.push_str(line);
        let separator = logical
            .char_indices()
            .find_map(|(index, ch)| {
                (ch == ':' && logical[index + 1..].chars().next().is_none_or(|next| next == ' ' || next == '\t')).then_some(index)
            })
            .ok_or_else(|| ohno::app_err!("malformed rustc dep-info rule"))?;
        let targets = dep_info_paths(&logical[..separator])?;
        let [target] = targets.as_slice() else {
            ohno::bail!("rustc dep-info rule must identify one output");
        };
        rules.push((target.clone(), dep_info_paths(&logical[separator + 1..])?));
        logical.clear();
    }
    if !logical.is_empty() || rules.is_empty() {
        ohno::bail!("incomplete rustc dep-info");
    }
    Ok(rules)
}

fn dep_info_paths(text: &str) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut path = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&' ') => {
                chars.next();
                path.push(' ');
            }
            ' ' if !path.is_empty() => paths.push(PathBuf::from(std::mem::take(&mut path))),
            ' ' => {}
            ch if ch.is_control() || ch == '\u{fffd}' => ohno::bail!("unrepresentable character in rustc dep-info path"),
            ch => path.push(ch),
        }
    }
    if !path.is_empty() {
        paths.push(PathBuf::from(path));
    }
    Ok(paths)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Extern {
    pub paths: BTreeSet<PathBuf>,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EmitMode {
    Check,
    Build,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PanicStrategy {
    Abort,
    Unwind,
}

impl PanicStrategy {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value {
            "abort" => Some(Self::Abort),
            "unwind" => Some(Self::Unwind),
            _ => None,
        }
    }
}

pub(super) fn panic_option(args: &[String]) -> Result<Option<PanicStrategy>> {
    if args.iter().any(|arg| arg.starts_with('@') || arg == "--") {
        ohno::bail!("opaque compiler arguments cannot establish a panic strategy");
    }
    let mut strategy = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let (spec, bundled) = if matches!(arg, "-C" | "--codegen") {
            (args.next(), false)
        } else if let Some(spec) = arg.strip_prefix("-C").or_else(|| arg.strip_prefix("--codegen=")) {
            (Some(spec), false)
        } else if let Some(spec) = arg
            .strip_prefix('-')
            .and_then(|short| short.trim_start_matches(['g', 'O', 'V', 'h', 'v']).strip_prefix('C'))
        {
            // rustc accepts grouped short options before a codegen option.
            (if spec.is_empty() { args.next() } else { Some(spec) }, true)
        } else {
            continue;
        };
        let Some(spec) = spec.filter(|spec| !spec.is_empty() && !spec.starts_with(['-', '='])) else {
            ohno::bail!("malformed compiler codegen option");
        };
        let (key, value) = spec.split_once('=').unwrap_or((spec, ""));
        if key != "panic" {
            continue;
        }
        if bundled {
            ohno::bail!("unsupported bundled compiler panic option");
        }
        let next = PanicStrategy::parse(value).ok_or_else(|| ohno::app_err!("unsupported compiler panic strategy"))?;
        if strategy.is_some_and(|previous| previous != next) {
            ohno::bail!("conflicting compiler panic options cannot distinguish planned jobs");
        }
        strategy = Some(next);
    }
    Ok(strategy)
}

pub(super) fn emit_mode(args: &[String]) -> Option<EmitMode> {
    let mut link = false;
    let mut metadata = false;
    for spec in values(args, "--emit").ok()?.into_iter().flat_map(|list| list.split(',')) {
        let kind = match spec.split_once('=') {
            Some((_, "")) => return None,
            Some((kind, _)) => kind,
            None => spec,
        };
        match kind {
            "link" => link = true,
            "metadata" => metadata = true,
            "asm" | "llvm-bc" | "llvm-ir" | "obj" | "dep-info" | "mir" | "thin-link-bitcode" => {}
            _ => return None,
        }
    }
    match (link, metadata) {
        (true, _) => Some(EmitMode::Build),
        (false, true) => Some(EmitMode::Check),
        (false, false) => None,
    }
}

pub(super) fn externs(args: &[String]) -> Result<BTreeMap<String, Extern>> {
    let mut externs: BTreeMap<String, Extern> = BTreeMap::new();
    for spec in values(args, "--extern")? {
        let (slot, path) = spec
            .split_once('=')
            .map_or((spec, None), |(slot, path)| (slot, Some(PathBuf::from(path))));
        let (options, alias) = slot.split_once(':').map_or((None, slot), |(options, alias)| (Some(options), alias));
        if !identifier(alias) || path.as_ref().is_some_and(|path| path.as_os_str().is_empty()) {
            ohno::bail!("malformed compiler extern slot {slot:?}");
        }
        let mut modifiers = BTreeSet::new();
        for option in options.into_iter().flat_map(|options| options.split(',')) {
            if !matches!(option, "priv" | "noprelude" | "nounused" | "force") || !modifiers.insert(option.to_owned()) {
                ohno::bail!("unsupported extern modifier {option:?} on {alias}");
            }
        }
        let noprelude = modifiers.contains("noprelude");
        let entry = externs.entry(alias.to_owned());
        if noprelude && path.is_none() && !matches!(&entry, Entry::Occupied(entry) if !entry.get().paths.is_empty()) {
            ohno::bail!("compiler extern modifier noprelude requires an explicit path for {alias}");
        }
        match entry {
            Entry::Vacant(entry) => {
                entry.insert(Extern {
                    paths: path.into_iter().collect(),
                    modifiers,
                });
            }
            Entry::Occupied(mut entry) => {
                let slot = entry.get_mut();
                slot.paths.extend(path);
                // Unlike the other modifiers, `noprelude` must be present on every occurrence.
                if !noprelude {
                    slot.modifiers.remove("noprelude");
                }
                slot.modifiers.extend(modifiers.into_iter().filter(|option| option != "noprelude"));
            }
        }
    }
    Ok(externs)
}

fn identifier(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
}

#[derive(Debug, Default)]
pub(super) struct DiagnosticStream {
    pub artifacts: BTreeSet<PathBuf>,
    pub unused: BTreeSet<String>,
    pub dep_info: Vec<PathBuf>,
}

pub(super) fn diagnostic_stream(stderr: &[u8]) -> Result<DiagnosticStream> {
    let mut stream = DiagnosticStream::default();
    let mut forced = false;
    let mut saw_unused_summary = false;
    let mut saw_unused_diagnostic = false;
    for line in std::str::from_utf8(stderr).into_app_err("rustc diagnostics are not UTF-8")?.lines() {
        let message: serde_json::Value = serde_json::from_str(line).into_app_err("invalid rustc JSON diagnostic stream")?;
        match message["$message_type"].as_str() {
            Some("artifact") => {
                let path = message["artifact"]
                    .as_str()
                    .ok_or_else(|| ohno::app_err!("rustc artifact message did not identify its output"))?;
                if message["emit"] == "dep-info" {
                    stream.dep_info.push(path.into());
                }
                stream.artifacts.insert(path.into());
            }
            Some("unused_extern") => {
                // rustc emits a single summary instead of individual lint diagnostics in this mode.
                if saw_unused_summary || saw_unused_diagnostic {
                    ohno::bail!("repeated or mixed rustc unused_extern summary");
                }
                saw_unused_summary = true;
                let level = message["lint_level"].as_str();
                if !matches!(level, Some("expect" | "warn" | "force-warn" | "deny" | "forbid")) {
                    ohno::bail!("invalid lint level in rustc unused_extern summary");
                }
                let names = message["unused_extern_names"]
                    .as_array()
                    .ok_or_else(|| ohno::app_err!("rustc unused_extern summary did not identify its alias list"))?;
                if !names.is_empty() {
                    if level != Some("force-warn") {
                        ohno::bail!("missing forced-lint diagnostic attestation for {LINT}");
                    }
                    forced = true;
                }
                for name in names {
                    let Some(alias) = name.as_str().filter(|alias| identifier(alias)) else {
                        ohno::bail!("invalid alias in rustc unused_extern summary");
                    };
                    if !stream.unused.insert(alias.into()) {
                        ohno::bail!("duplicate alias in rustc unused_extern summary");
                    }
                }
            }
            Some("diagnostic") if message["code"]["code"].as_str() == Some(LINT) => {
                if saw_unused_summary {
                    ohno::bail!("repeated or mixed rustc unused_extern summary");
                }
                saw_unused_diagnostic = true;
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
                if message["level"] != "warning" || !identifier(alias) || !identifier(consumer) || !stream.unused.insert(alias.into()) {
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
        if !stream.unused.is_empty() && !forced {
            ohno::bail!("missing forced-lint diagnostic attestation for {LINT}");
        }
    }
    Ok(stream)
}

pub(super) fn run_compiler(mut command: Command, arguments: &[OsString], capture: &Path) -> Result<ExitCode> {
    let output = command.output().into_app_err("failed to run rustc for compiler attestation")?;
    let forward = || {
        std::io::stdout()
            .write_all(&output.stdout)
            .into_app_err("failed to forward rustc stdout")?;
        std::io::stderr()
            .write_all(&output.stderr)
            .into_app_err("failed to forward rustc stderr")
    };
    if !output.status.success() {
        forward()?;
        return Ok(output
            .status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .map_or(ExitCode::FAILURE, ExitCode::from));
    }

    let args: Vec<String> = arguments
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| ohno::app_err!("non-Unicode rustc argument"))
        })
        .collect::<Result<_>>()?;
    if let Some(probes) = std::env::var_os(PLATFORM_PROBE_VAR) {
        record_probe(&args, &output.stdout, &output.stderr, Path::new(&probes))?;
        forward()?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.iter().any(|arg| arg == "--print" || arg.starts_with("--print=")) || values(&args, "--crate-name")?.is_empty() {
        forward()?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.iter().any(|arg| arg.starts_with('@')) {
        ohno::bail!("opaque rustc response file in Cargo compiler invocation");
    }
    let DiagnosticStream {
        artifacts: outputs,
        unused,
        dep_info,
    } = diagnostic_stream(&output.stderr)?;
    let cwd = std::env::current_dir().into_app_err("cannot resolve compiler working directory")?;
    let dep_info = if std::env::var_os(SOURCE_PROBE_VAR).is_some() {
        Some(DepInfo::read(&dep_info, &cwd)?)
    } else {
        None
    };
    forward()?;
    let externs = externs(&args)?;
    if outputs.is_empty() || unused.iter().any(|alias| !externs.contains_key(alias)) {
        ohno::bail!("rustc compilation lacks an output attestation or reported an unbound extern");
    }
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| ohno::app_err!("rustc compilation is missing CARGO_MANIFEST_DIR"))?;
    let record = Invocation {
        manifest_dir,
        cwd,
        args,
        outputs,
        unused,
        dep_info,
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
    fn panic_options_require_supported_spelling_and_agreement() {
        for (args, expected) in [
            (&["-C", "panic=abort"][..], Some(PanicStrategy::Abort)),
            (&["-Cpanic=unwind"], Some(PanicStrategy::Unwind)),
            (&["--codegen", "panic=abort"], Some(PanicStrategy::Abort)),
            (&["--codegen=panic=unwind"], Some(PanicStrategy::Unwind)),
            (&["-Cpanic=unwind", "--codegen", "panic=unwind"], Some(PanicStrategy::Unwind)),
            (&["-Cpanic-in-drop=abort", "-C", "link-arg=panic=abort"], None),
        ] {
            let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            assert_eq!(panic_option(&args).unwrap(), expected, "{args:?}");
        }
        for args in [
            &["-C", "panic=abort", "--codegen=panic=unwind"][..],
            &["--codegen=panic=unwind", "-Cpanic=abort"],
            &["-C"],
            &["--codegen", "--test"],
            &["-C", "panic"],
            &["--codegen=panic="],
            &["-Cpanic=immediate-abort"],
            &["-C=panic=abort"],
            &["-gOCpanic=abort"],
            &["-gC", "panic=unwind"],
            &["-Cpanic=unwind", "@flags"],
            &["--", "-Cpanic=unwind"],
        ] {
            let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            assert!(panic_option(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn target_probe_cfg_excludes_the_preamble_but_keeps_cfg_after_the_delimiter() {
        for (bin, sysroot) in [("___", "/toolchain"), ("___.exe", r"C:\toolchain")] {
            let stdout = format!("{bin}\nlib___.rlib\n{sysroot}\noff\npacked\n___\nunix\nproc_macro\n___\ntarget_os=\"linux\"\n");
            let cfg = target_probe_cfg(&["bin", "rlib"], &stdout, b"").unwrap();
            assert_eq!(cfg, ["unix", "___", "target_os=\"linux\""]);
        }
    }

    #[test]
    fn target_probe_cfg_consumes_no_filename_for_unsupported_or_unknown_crate_types() {
        let stdout = "___.wasm\nlib___.rlib\n/toolchain\noff\n___\ntarget_arch=\"wasm32\"\n";
        let stderr = b"warning: dropping unsupported crate type `dylib` for target `wasm32-unknown-unknown`\n\
                       warning: unknown crate type `custom`\n";
        let cfg = target_probe_cfg(&["bin", "dylib", "rlib", "custom"], stdout, stderr).unwrap();
        assert_eq!(cfg, ["target_arch=\"wasm32\""]);
    }

    #[test]
    fn target_probe_cfg_rejects_missing_delimiters_and_malformed_cfg() {
        for (stdout, diagnostic) in [
            ("___\nlib___.rlib\n/toolchain\noff\nunix\n", "missing its crate-name delimiter"),
            ("___\nlib___.rlib\n/toolchain\noff\n___\ninvalid cfg\n", "unsupported rustc cfg"),
        ] {
            let err = target_probe_cfg(&["bin", "rlib"], stdout, b"").unwrap_err();
            assert!(err.to_string().contains(diagnostic), "{err}");
        }
    }

    #[test]
    fn reads_rustc_dep_info_without_treating_drive_colons_or_targets_as_sources() {
        let parse = |text| dep_info_rules(ValidatedDepInfo::parse(text)?);
        let rules = parse(
            "C:\\out\\a.d: C:\\my\\ source\\lib.rs \\\r\n  include\\ file.txt\r\n\
             C:\\out\\a.rmeta: C:\\my\\ source\\lib.rs\r\n\
             include\\ file.txt:\r\n# env-dep:CARGO_PKG_NAME=fixture\r\n",
        )
        .unwrap();
        assert_eq!(
            rules,
            [
                (r"C:\out\a.d".into(), vec![r"C:\my source\lib.rs".into(), "include file.txt".into()]),
                (r"C:\out\a.rmeta".into(), vec![r"C:\my source\lib.rs".into()]),
                ("include file.txt".into(), vec![]),
            ]
        );
        assert!(parse("foo.d: lib.rs \\\r\n").unwrap_err().to_string().contains("incomplete"));
        assert!(parse("foo.d lib.rs").unwrap_err().to_string().contains("malformed"));
    }

    #[test]
    fn environment_records_distinguish_unset_empty_and_escaped_values() {
        let records = environment_dependencies("# env-dep:CARGO_PKG_NAME\n# env-dep:CARGO_PKG_VERSION=\n").unwrap();
        assert_eq!(records[&EnvKey::Name], None);
        assert_eq!(records[&EnvKey::Version].as_deref(), Some(""));
        let escaped = environment_dependencies("# env-dep:CARGO_PKG_NAME=C:\\\\pkg=a\\nnext\\rreturn\n").unwrap();
        assert_eq!(escaped[&EnvKey::Name].as_deref(), Some("C:\\pkg=a\nnext\rreturn"));

        for malformed in [
            "# env-dep:CARGO_PKG_NAME\n# env-dep:CARGO_PKG_NAME=",
            "# env-dep:CARGO_PKG_NAME=\\=secret",
            "# env-dep:CARGO_PKG_NAME\\=secret",
            "# env-dep:CARGO_PKG_NAME=secret\\",
            "# env-dep CARGO_PKG_NAME=secret",
            "probe.d: source.rs \\\n# env-dep:CARGO_PKG_NAME=secret",
        ] {
            let error = environment_dependencies(malformed).unwrap_err().to_string();
            assert!(error.contains(ENVIRONMENT_REJECTED) && !error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn manifest_directory_environment_records_are_rejected_without_disclosing_values() {
        for record in [
            "# env-dep:CARGO_MANIFEST_DIR\n",
            "# env-dep:CARGO_MANIFEST_DIR=\n",
            "# env-dep:CARGO_MANIFEST_DIR=C:\\\\SENTINEL\n",
        ] {
            let error = environment_dependencies(record).unwrap_err().to_string();
            assert!(error.contains(ENVIRONMENT_REJECTED) && !error.contains("SENTINEL"), "{error}");
        }
    }

    #[test]
    fn continued_dep_info_cannot_hide_environment_values_in_fresh_or_replayed_evidence() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let output = PathBuf::from("fixture.d");
        let text = "malformed rule\nfixture.d: lib.rs \\\r\n# env-dep:CARGO_PKG_NAME=sentinel-secret\r\n";
        std::fs::write(fixture.path().join(&output), text).unwrap();
        let fresh = DepInfo::read(std::slice::from_ref(&output), fixture.path()).unwrap_err();
        let replayed: DepInfo = serde_json::from_value(serde_json::json!({ "output": output, "text": text })).unwrap();
        let replayed = replayed.prerequisites(fixture.path(), None).unwrap_err();
        for error in [fresh, replayed] {
            let message = error.to_string();
            assert!(
                message.contains(ENVIRONMENT_REJECTED) && !message.contains("sentinel-secret"),
                "{message}"
            );
        }
    }

    #[test]
    fn compiler_probes_reject_incomplete_or_invalid_external_responses() {
        let fixture = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let log = fixture.path().join("platforms.jsonl");
        for output in [b"host: x86_64\nhost: aarch64\n".as_slice(), b"host: invalid host\n", b"host: \n"] {
            assert!(
                record_probe(&["-vV".into()], output, b"", &log)
                    .unwrap_err()
                    .to_string()
                    .contains("host")
            );
        }
        let args = ["-", "--crate-name=___", "--print=cfg"].map(str::to_owned);
        assert!(
            record_probe(&args, b"", b"", &log)
                .unwrap_err()
                .to_string()
                .contains("unsupported Cargo target-info")
        );
        let mut args = [
            "-",
            "--crate-name=___",
            "--print=file-names",
            "--print=sysroot",
            "--print=split-debuginfo",
            "--print=crate-name",
            "--print=cfg",
            "--crate-type=bin",
        ]
        .map(str::to_owned)
        .to_vec();
        for (output, diagnostic) in [
            ("wrong filename\n/toolchain\n___\nunix\n", "missing a filename"),
            ("___\n\n___\nunix\n", "missing its sysroot"),
        ] {
            assert!(
                record_probe(&args, output.as_bytes(), b"", &log)
                    .unwrap_err()
                    .to_string()
                    .contains(diagnostic)
            );
        }
        args.extend([
            "--target=x86_64-unknown-linux-gnu".to_owned(),
            "--target=aarch64-unknown-linux-gnu".to_owned(),
        ]);
        assert!(
            record_probe(&args, b"", b"", &log)
                .unwrap_err()
                .to_string()
                .contains("multiple --target")
        );
        assert!(!log.exists());
        std::fs::create_dir(&log).unwrap();
        assert!(
            record_probe(&["-vV".into()], b"host: x86_64-unknown-linux-gnu\n", b"", &log)
                .unwrap_err()
                .to_string()
                .contains("cannot retain")
        );
    }

    #[test]
    fn dep_info_must_be_notified_by_kind_and_identify_its_primary_input() {
        let cwd = Path::new(if cfg!(windows) { r"C:\fixture" } else { "/fixture" });
        let only_metadata = diagnostic_stream(br#"{"$message_type":"artifact","artifact":"named.d","emit":"metadata"}"#).unwrap();
        let error = DepInfo::read(&only_metadata.dep_info, cwd).unwrap_err();
        assert!(error.to_string().contains("dep-info artifact notification"));
        let evidence = DepInfo {
            output: "named.d".into(),
            text: "named.d: different.rs\ninput.rs:\n".into(),
        };
        let error = evidence.prerequisites(cwd, Some(Path::new("input.rs"))).unwrap_err();
        assert!(error.to_string().contains("does not identify primary input"));
    }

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
            diagnostic_stream(message.to_string().as_bytes()).unwrap().unused,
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
    fn unused_extern_summaries_keep_artifacts_and_attest_only_listed_aliases() {
        let artifact = r#"{"$message_type":"artifact","artifact":"consumer.d","emit":"dep-info"}"#;
        for level in ["expect", "warn", "force-warn", "deny", "forbid"] {
            let input =
                format!("{artifact}\n{{\"$message_type\":\"unused_extern\",\"lint_level\":\"{level}\",\"unused_extern_names\":[]}}");
            let stream = diagnostic_stream(input.as_bytes()).unwrap();
            assert!(stream.unused.is_empty());
            assert_eq!(stream.artifacts, BTreeSet::from(["consumer.d".into()]));
            assert_eq!(stream.dep_info, [PathBuf::from("consumer.d")]);
        }

        let summary = br#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["first","second_alias"]}"#;
        let stream = diagnostic_stream(summary).unwrap();
        assert_eq!(stream.unused, BTreeSet::from(["first".into(), "second_alias".into()]));
    }

    #[test]
    fn rejects_invalid_unused_extern_summaries_and_unknown_messages() {
        for input in [
            r#"{"$message_type":"unused_extern","unused_extern_names":[]}"#,
            r#"{"$message_type":"unused_extern","lint_level":1,"unused_extern_names":[]}"#,
            r#"{"$message_type":"unused_extern","lint_level":"allow","unused_extern_names":[]}"#,
            r#"{"$message_type":"unused_extern","lint_level":"warn"}"#,
            r#"{"$message_type":"unused_extern","lint_level":"warn","unused_extern_names":"alias"}"#,
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[1]}"#,
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["a-b"]}"#,
            r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["alias","alias"]}"#,
            r#"{"$message_type":"unused_extern","lint_level":"warn","unused_extern_names":["alias"]}"#,
            r#"{"$message_type":"unused_externs","lint_level":"force-warn","unused_extern_names":[]}"#,
        ] {
            assert!(diagnostic_stream(input.as_bytes()).is_err(), "{input}");
        }
    }

    #[test]
    fn rejects_repeated_or_mixed_unused_extern_summaries_even_when_empty() {
        let summary = r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[]}"#;
        let diagnostic = serde_json::json!({
            "$message_type": "diagnostic",
            "level": "warning",
            "code": {"code": LINT},
            "message": "extern crate `alias` is unused in crate `consumer`",
            "children": [{
                "level": "note",
                "message": "requested on the command line with `--force-warn unused-crate-dependencies`"
            }]
        })
        .to_string();
        for (first, second) in [(summary, summary), (summary, &diagnostic), (&diagnostic, summary)] {
            let input = format!("{first}\n{second}");
            let error = diagnostic_stream(input.as_bytes()).unwrap_err();
            assert!(error.to_string().contains("repeated or mixed"), "{error}");
        }
    }

    #[test]
    fn folds_extern_occurrences_without_losing_paths_or_effective_modifiers() {
        let args = [
            "--extern=noprelude,priv:alias=first",
            "--extern",
            "noprelude,priv:alias=first",
            "--extern=noprelude,nounused:alias=second",
            "--extern=noprelude:kept=first",
            "--extern=noprelude:kept",
        ];
        let slots = externs(&args.map(str::to_owned)).unwrap();
        assert_eq!(slots["alias"].paths, BTreeSet::from(["first".into(), "second".into()]));
        assert_eq!(
            slots["alias"].modifiers,
            BTreeSet::from(["priv".into(), "nounused".into(), "noprelude".into()])
        );
        assert_eq!(slots["kept"].modifiers, BTreeSet::from(["noprelude".into()]));

        let mut args = args.map(str::to_owned).to_vec();
        args.extend(["--extern=force:alias".into(), "--extern=noprelude:alias".into()]);
        let folded = externs(&args).unwrap();
        assert_eq!(folded["alias"].paths, slots["alias"].paths);
        assert_eq!(
            folded["alias"].modifiers,
            BTreeSet::from(["priv".into(), "nounused".into(), "force".into()])
        );
    }

    #[test]
    fn rejects_invalid_extern_occurrences_even_when_another_occurrence_is_valid() {
        for (invalid, diagnostic) in [
            ("--extern=:alias=first", "unsupported extern modifier"),
            ("--extern=priv,,nounused:alias=first", "unsupported extern modifier"),
            ("--extern=noprelude,unknown:alias=first", "unsupported extern modifier"),
            ("--extern=noprelude:alias", "requires an explicit path"),
            ("--extern=alias=", "malformed compiler extern slot"),
            ("--extern=bad-alias=first", "malformed compiler extern slot"),
        ] {
            let args = [invalid, "--extern=alias=first"].map(str::to_owned);
            let error = externs(&args).unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
    }
}
