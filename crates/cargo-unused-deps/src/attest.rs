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

pub(super) enum RecordStream {
    Compiler,
    Suite,
}

impl RecordStream {
    pub(super) fn record(&self, line: &str) -> Result<Option<serde_json::Value>> {
        let json_space = |ch| matches!(ch, ' ' | '\t' | '\r' | '\n');
        let opening = line
            .trim_start_matches(json_space)
            .strip_prefix('{')
            .map(|rest| rest.trim_start_matches(json_space));
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(value) => {
                let recognized = match self {
                    Self::Compiler => value.get("$message_type").is_some(),
                    Self::Suite => {
                        matches!(value["type"].as_str(), Some("suite" | "test"))
                            || value.get("type").is_some() && value.get("event").is_some()
                    }
                };
                Ok(recognized.then_some(value))
            }
            Err(error) => match self {
                Self::Compiler if opening.is_some_and(|rest| rest.starts_with(r#""$message_type""#)) => {
                    Err(error).into_app_err("invalid rustc JSON diagnostic stream")
                }
                Self::Suite
                    if opening
                        .and_then(|rest| rest.strip_prefix(r#""type""#))
                        .and_then(|rest| rest.trim_start_matches(json_space).strip_prefix(':'))
                        .map(|rest| rest.trim_start_matches(json_space))
                        .is_some_and(|rest| rest.starts_with(r#""suite""#) || rest.starts_with(r#""test""#)) =>
                {
                    Err(error).into_app_err("invalid rustdoc test event")
                }
                _ => Ok(None),
            },
        }
    }
}

pub(super) fn diagnostic_stream(stderr: &[u8]) -> Result<DiagnosticStream> {
    let mut stream = DiagnosticStream::default();
    let mut forced = false;
    let mut saw_unused_summary = false;
    let mut saw_unused_diagnostic = false;
    for line in std::str::from_utf8(stderr).into_app_err("rustc diagnostics are not UTF-8")?.lines() {
        let Some(message) = RecordStream::Compiler.record(line)? else {
            continue;
        };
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
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
