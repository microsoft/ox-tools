// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Local compiler records captured by the rustc wrapper.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use ohno::IntoAppError;
use serde::{Deserialize, Serialize};

use crate::Result;

pub(super) const CAPTURE_VAR: &str = "CARGO_UNUSED_DEPS_RUSTC_RECORDS";
pub(super) const PLATFORM_PROBE_VAR: &str = "CARGO_UNUSED_DEPS_PLATFORM_PROBES";
pub(super) const LINT: &str = "unused_crate_dependencies";

/// The placeholder crate name Cargo passes to rustc in its target-info probe.
///
/// Cargo echoes it back in every probed filename and as the `crate-name` print that delimits the cfg lines.
const PROBE_CRATE_NAME: &str = "___";

/// The `--print` requests of Cargo's target-info probe, in the order Cargo sends them and the response follows.
const PROBE_PRINTS: [&str; 5] = ["file-names", "sysroot", "split-debuginfo", "crate-name", "cfg"];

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
    } else if values(args, "--crate-name")? == [PROBE_CRATE_NAME] && values(args, "--print")?.contains(&"cfg") {
        // #[gamma::skip(try.propagate_to_unwrap, reason = "the enclosing condition already read --print from these same arguments with values(...)? and only reaches this branch when it succeeded; values is a pure function of its inputs, so this second read cannot fail", tag = "equivalent")]
        if args.first().is_none_or(|first| first != "-") || values(args, "--print")? != PROBE_PRINTS {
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
    // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "PlatformProbe holds only Strings, an Option<String> and a Vec<String>, and serde_json::to_vec fails only for non-string map keys or I/O errors writing into its own Vec, so the error arm and its message are unreachable", tag = "equivalent")]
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
        if !unsupported && !lines.next().is_some_and(|line| line.contains(PROBE_CRATE_NAME)) {
            ohno::bail!("Cargo target-info probe response is missing a filename for crate type {crate_type}");
        }
    }
    if lines.next().is_none_or(str::is_empty) {
        ohno::bail!("Cargo target-info probe response is missing its sysroot");
    }
    if !lines.by_ref().any(|line| line == PROBE_CRATE_NAME) {
        ohno::bail!("Cargo target-info probe response is missing its crate-name delimiter");
    }
    // Cargo's probe also requests the proc-macro crate type, which makes rustc print a `proc_macro` cfg. It describes
    // the probe crate rather than the platform, and Cargo 0.97 excludes it from platform cfg too.
    let cfg: Vec<_> = lines.filter(|line| *line != "proc_macro").map(str::to_owned).collect();
    crate::audit::parse_probe_cfg(&cfg)?;
    Ok(cfg)
}

/// A completed, successful rustc compilation retained by the compiler wrapper.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Invocation {
    /// `CARGO_MANIFEST_DIR`, identifying the package being compiled.
    pub manifest_dir: PathBuf,
    /// The compiler's working directory, the base for relative compiler arguments and outputs.
    pub cwd: PathBuf,
    pub args: Vec<String>,
    pub outputs: BTreeSet<PathBuf>,
    pub unused: BTreeSet<String>,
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
        // #[gamma::skip(collection.reverse_array, reason = "trim_start_matches treats the array as an unordered character set, so reversing it strips exactly the same prefix", tag = "equivalent")]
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
        // #[gamma::skip(collection.reverse_array, reason = "starts_with treats the array as an unordered character set, so reversing it matches exactly the same specs", tag = "equivalent")]
        let Some(spec) = spec.filter(|spec| !spec.is_empty() && !spec.starts_with(['-', '='])) else {
            ohno::bail!("malformed compiler codegen option");
        };
        // #[gamma::skip(literal.str_to_xyzzy, reason = "the default value is read only for a panic key, where PanicStrategy::parse rejects both an empty and an xyzzy value with the same unsupported strategy error", tag = "equivalent")]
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
            // rustc's `--extern` modifiers: `priv` marks a private dependency, `noprelude` keeps the crate out of the
            // extern prelude, `nounused` silences the unused lint for it and `force` loads it even when no code refers to it.
            // Any other option is unknown to this audit, so it fails rather than guessing its effect.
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
    attest_output(
        &output,
        arguments,
        |key| std::env::var_os(key),
        std::env::current_dir,
        || forward_output(&output, &mut std::io::stdout(), &mut std::io::stderr()),
        |record| retain(record, capture),
    )
}

/// Relays rustc's captured `output` to this wrapper's `stdout` and `stderr`, as Cargo expects from rustc.
fn forward_output(output: &Output, stdout: &mut impl std::io::Write, stderr: &mut impl std::io::Write) -> Result<()> {
    stdout.write_all(&output.stdout).into_app_err("failed to forward rustc stdout")?;
    stderr.write_all(&output.stderr).into_app_err("failed to forward rustc stderr")
}

/// Decide what a finished rustc invocation attests: `forward` relays its output and `retain` keeps the record.
fn attest_output(
    output: &Output,
    arguments: &[OsString],
    environment: impl Fn(&str) -> Option<OsString>,
    current_dir: impl FnOnce() -> std::io::Result<PathBuf>,
    mut forward: impl FnMut() -> Result<()>,
    retain: impl FnOnce(&Invocation) -> Result<()>,
) -> Result<ExitCode> {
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
    if let Some(probes) = environment(PLATFORM_PROBE_VAR) {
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
    } = diagnostic_stream(&output.stderr)?;
    let cwd = current_dir().into_app_err("cannot resolve compiler working directory")?;
    forward()?;
    let externs = externs(&args)?;
    if outputs.is_empty() || unused.iter().any(|alias| !externs.contains_key(alias)) {
        ohno::bail!("rustc compilation lacks an output attestation or reported an unbound extern");
    }
    let manifest_dir = environment("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| ohno::app_err!("rustc compilation is missing CARGO_MANIFEST_DIR"))?;
    retain(&Invocation {
        manifest_dir,
        cwd,
        args,
        outputs,
        unused,
    })?;
    Ok(ExitCode::SUCCESS)
}

fn retain(record: &Invocation, capture: &Path) -> Result<()> {
    let file = tempfile::Builder::new()
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "the prefix only labels the file for people inspecting a capture directory: compiler_records reads and decodes every entry regardless of its name, and the random suffix keeps names unique with any prefix", tag = "equivalent")]
        .prefix("rustc-")
        .tempfile_in(capture)
        .into_app_err("cannot create compiler attestation")?;
    serde_json::to_writer(file.as_file(), record).into_app_err("cannot write compiler attestation")?;
    // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "NamedTempFile::keep fails only when the OS refuses to release the cleanup of a file this process just created and wrote; no in-process input provokes that, while retain's naming, write and decode failures are covered by retained_attestations_decode_and_unwritable_records_fail in attest/tests.rs", tag = "native-boundary")]
    file.keep().into_app_err("cannot retain completed compiler attestation")?;
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
