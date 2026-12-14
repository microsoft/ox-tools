// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Compile evidence: which dependencies rustc actually loaded.
//!
//! The tool never parses Rust. It asks rustc, by enabling the
//! `unused_crate_dependencies` lint for its own build and reading the
//! diagnostics cargo forwards as JSON.

use std::borrow::Cow;
#[cfg(test)]
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::{env, fs};

#[cfg(test)]
use cargo_metadata::TargetKind;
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

/// One cargo target, which may be compiled as more than one unit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[cfg(test)]
struct Target {
    /// Manifest of the package the target belongs to.
    manifest_path: PathBuf,

    /// The exact Cargo kind, since a library and binary can have the same name.
    kind: TargetKind,

    /// The target's name within its Cargo kind.
    name: String,

    /// The source file distinguishes declarations that Cargo reports with the same name and kind.
    src_path: PathBuf,
}

#[cfg(test)]
impl Target {
    fn is_code(&self) -> bool {
        matches!(
            self.kind,
            TargetKind::Lib
                | TargetKind::RLib
                | TargetKind::DyLib
                | TargetKind::CDyLib
                | TargetKind::StaticLib
                | TargetKind::ProcMacro
                | TargetKind::Bin
        )
    }

    fn is_development(&self) -> bool {
        matches!(self.kind, TargetKind::Test | TargetKind::Bench | TargetKind::Example)
    }
}

/// Which units of a target a dependency was in scope for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum Scope {
    /// Available to every unit: a normal dependency.
    Always,

    /// Available only where `cfg(test)` code is: a dev-dependency.
    DevelopmentOnly,
}

/// Everything the compiler told us about one selection of packages.
#[derive(Debug, Default)]
#[cfg(test)]
pub struct Evidence {
    /// How many units cargo compiled for each target.
    units: BTreeMap<Target, usize>,

    /// How many of those units reported a given dependency unused.
    reports: BTreeMap<(Target, String), usize>,
}

#[cfg(test)]
impl Evidence {
    /// Whether any default-target code unit loaded `name`.
    ///
    /// In the plain pass, Cargo can compile one target multiple times with
    /// different features, for example for a workspace member and a build
    /// dependency. If the extern was in scope for every unit, fewer reports
    /// than artifacts means at least one unit loaded it. For optional or
    /// target-specific dependencies, a silent unit may not have had the extern
    /// at all, so keep requiring zero reports for the target.
    ///
    /// Do not use the `--all-targets` pass here: its diagnostics cannot separate
    /// plain units from `cfg(test)` units, which may use different dependencies.
    pub fn used_by_plain_unit(&self, manifest_path: &Path, name: &str, always_in_scope: bool) -> bool {
        self.targets_of(manifest_path).filter(|target| target.is_code()).any(|target| {
            let reports = self.reports_for(target, name);
            if always_in_scope {
                let units = self.units.get(target).copied().unwrap_or_default();
                reports < units
            } else {
                reports == 0
            }
        })
    }

    /// Whether any unit that had `name` in scope loaded it.
    ///
    /// This one needs no assumption about which unit spoke: a unit reports
    /// exactly when it had the dependency in scope and did not use it, so fewer
    /// reports than in-scope units means some in-scope unit used it.
    pub fn used_by_any_unit(&self, manifest_path: &Path, name: &str, scope: Scope) -> bool {
        let in_code_target = self.targets_of(manifest_path).filter(|target| target.is_code()).any(|target| {
            let units = self.units.get(target).copied().unwrap_or_default();
            let reports = self.reports_for(target, name);

            match scope {
                // A normal dependency is in scope for every unit of the target.
                Scope::Always => reports < units,

                // A dev-dependency is in scope only for the `cfg(test)` unit, so
                // that unit is the only one that can report, and any report is
                // its report. It exists only when the target was compiled twice.
                Scope::DevelopmentOnly => units >= 2 && reports == 0,
            }
        });

        in_code_target
            || self
                .targets_of(manifest_path)
                .filter(|target| target.is_development())
                .any(|target| {
                    // Test, bench and example targets have both kinds of dependency
                    // in scope for every unit, and are themselves compiled twice
                    // when declared `test = true`.
                    let units = self.units.get(target).copied().unwrap_or_default();

                    self.reports_for(target, name) < units
                })
    }

    /// Whether the build script loaded `name`.
    pub fn used_by_build_script(&self, manifest_path: &Path, name: &str) -> bool {
        self.targets_of(manifest_path)
            .filter(|target| target.kind == TargetKind::CustomBuild)
            .any(|target| self.reports_for(target, name) == 0)
    }

    /// Only yields targets with at least one `compiler-artifact` message, so zero
    /// reports can count as use rather than a missing compilation.
    fn targets_of<'a>(&'a self, manifest_path: &'a Path) -> impl Iterator<Item = &'a Target> {
        self.units.keys().filter(move |target| target.manifest_path == manifest_path)
    }

    /// How many units of `target` reported `name` unused.
    fn reports_for(&self, target: &Target, name: &str) -> usize {
        self.reports.get(&(target.clone(), name.to_owned())).copied().unwrap_or_default()
    }
}

#[cfg(test)]
fn wrapper_executable(executable: std::io::Result<PathBuf>, check_config: impl FnOnce() -> Result<()>) -> Result<PathBuf> {
    let wrapper = executable.into_app_err("failed to locate this executable to use as the rustc wrapper")?;
    check_config()?;
    Ok(wrapper)
}

#[cfg(test)]
fn gather_with(
    manifest_path: &Path,
    selection: &[OsString],
    target_dir: &Path,
    all_targets: bool,
    environment: impl Fn(&str) -> Option<OsString>,
    setup: impl FnOnce() -> Result<PathBuf>,
    run: impl FnOnce(Command) -> std::io::Result<std::process::Output>,
) -> Result<Evidence> {
    let mut command = Command::new(cargo_or_default(environment("CARGO")));
    command
        .arg("check")
        .arg("--manifest-path")
        .arg(dunce::simplified(manifest_path))
        .args(selection);
    let wrapper = setup()?;
    let inner = environment("RUSTC_WORKSPACE_WRAPPER")
        .filter(|value| !value.is_empty())
        .or_else(|| environment("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER").filter(|value| !value.is_empty()));
    if let Some(inner) = inner {
        command.env(INNER_WRAPPER_VAR, inner);
    }
    command.env("RUSTC_WORKSPACE_WRAPPER", wrapper);
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "dispatch tests the wrapper marker for presence; its value is never read")]
    command.env(WRAPPER_VAR, "1");

    if all_targets {
        command.arg("--all-targets");
    }

    command
        .arg("--all-features")
        .arg("--target-dir")
        .arg(dunce::simplified(target_dir))
        .arg("--message-format=json");
    let output = run(command).into_app_err("failed to run `cargo check` to collect compile evidence")?;

    if !output.status.success() {
        ohno::bail!(
            "`cargo check` failed while collecting compile evidence:\n{}",
            failure_diagnostics(&output.stdout, &output.stderr)
        );
    }

    parse(&String::from_utf8_lossy(&output.stdout))
}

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

/// Use Cargo selected by the environment or its conventional executable name.
#[cfg(test)]
fn cargo_or_default(selected: Option<OsString>) -> OsString {
    selected.unwrap_or_else(|| OsString::from("cargo"))
}

/// Read cargo's JSON stream into evidence.
#[cfg(test)]
fn parse(stdout: &str) -> Result<Evidence> {
    let mut evidence = Evidence::default();

    for line in stdout.lines().filter(|line| line.starts_with('{')) {
        let message: serde_json::Value = serde_json::from_str(line).into_app_err("cargo emitted a line that is not valid JSON")?;
        let Some(target) = target_of(&message) else {
            continue;
        };

        match message.get("reason").and_then(serde_json::Value::as_str) {
            Some("compiler-artifact") => *evidence.units.entry(target).or_default() += 1,
            Some("compiler-message") if is_lint(&message) => {
                if let Some(name) = reported_name(&message) {
                    *evidence.reports.entry((target, name)).or_default() += 1;
                }
            }
            _ => {}
        }
    }

    Ok(evidence)
}

/// The target a cargo message came from, when it identifies one.
#[cfg(test)]
fn target_of(message: &serde_json::Value) -> Option<Target> {
    let manifest_path = message.get("manifest_path").and_then(serde_json::Value::as_str)?;
    let target = message.get("target")?;
    let kind = TargetKind::from(target.get("kind")?.get(0)?.as_str()?);
    if matches!(kind, TargetKind::Unknown(_)) {
        return None;
    }
    let name = target.get("name")?.as_str()?;
    let src_path = target.get("src_path")?.as_str()?;

    Some(Target {
        manifest_path: PathBuf::from(manifest_path),
        kind,
        name: name.to_owned(),
        src_path: PathBuf::from(src_path),
    })
}

/// Whether a compiler message is the lint this tool listens for.
#[cfg(test)]
fn is_lint(message: &serde_json::Value) -> bool {
    message
        .get("message")
        .and_then(|inner| inner.get("code"))
        .and_then(|code| code.get("code"))
        .and_then(serde_json::Value::as_str)
        == Some(LINT)
}

/// The dependency named by an `extern crate ... is unused` diagnostic.
///
/// rustc states the name in prose rather than in a structured field, so it is
/// read back from between the first pair of backticks. The alternative,
/// `--json unused-externs`, collides with the `--message-format` cargo needs.
#[cfg(test)]
fn reported_name(message: &serde_json::Value) -> Option<String> {
    let text = message.get("message")?.get("message")?.as_str()?;
    let (_, after) = text.split_once('`')?;
    let (name, _) = after.split_once('`')?;

    Some(name.replace('-', "_"))
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod campaign_collection_tests {
    use super::*;

    fn output(success: bool, stdout: &[u8], stderr: &[u8]) -> std::process::Output {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt as _;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt as _;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(if success { 0 } else { 256 }),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn compile_evidence_uses_safe_windows_cargo_path_spellings() {
        use std::ffi::OsStr;

        let volume_manifest = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\ws\Cargo.toml";
        let volume_target = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\ws\evidence\plain";
        for (manifest, target, all_targets, expected_manifest, expected_target) in [
            (
                r"\\?\C:\ws\Cargo.toml",
                r"\\?\C:\ws\evidence\plain",
                false,
                r"C:\ws\Cargo.toml",
                r"C:\ws\evidence\plain",
            ),
            (
                r"\\?\C:\ws\Cargo.toml",
                r"\\?\C:\ws\evidence\all-targets",
                true,
                r"C:\ws\Cargo.toml",
                r"C:\ws\evidence\all-targets",
            ),
            (
                r"C:\ws\Cargo.toml",
                r"C:\ws\evidence\plain",
                false,
                r"C:\ws\Cargo.toml",
                r"C:\ws\evidence\plain",
            ),
            (volume_manifest, volume_target, false, volume_manifest, volume_target),
        ] {
            gather_with(
                Path::new(manifest),
                &[],
                Path::new(target),
                all_targets,
                |_| None,
                || Ok("shim".into()),
                |command| {
                    let args: Vec<_> = command.get_args().collect();
                    assert!(
                        args.windows(2)
                            .any(|pair| pair == [OsStr::new("--manifest-path"), OsStr::new(expected_manifest)])
                    );
                    assert!(
                        args.windows(2)
                            .any(|pair| pair == [OsStr::new("--target-dir"), OsStr::new(expected_target)])
                    );
                    Ok(output(true, b"", b""))
                },
            )
            .expect("a successful empty stream is valid");
        }
    }

    #[test]
    fn compile_evidence_command_preserves_flags_wrapper_chain_and_failure_contexts() {
        for all_targets in [false, true] {
            for inner_key in [None, Some("RUSTC_WORKSPACE_WRAPPER"), Some("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER")] {
                let result = gather_with(
                    Path::new("Cargo.toml"),
                    &["--workspace".into()],
                    Path::new("evidence"),
                    all_targets,
                    |key| {
                        if key == "CARGO" {
                            Some("custom-cargo".into())
                        } else if Some(key) == inner_key {
                            Some("inner".into())
                        } else {
                            None
                        }
                    },
                    || Ok("shim".into()),
                    |command| {
                        assert_eq!(command.get_program(), "custom-cargo");
                        let mut args = vec!["check", "--manifest-path", "Cargo.toml", "--workspace"];
                        if all_targets {
                            args.push("--all-targets");
                        }
                        args.extend(["--all-features", "--target-dir", "evidence", "--message-format=json"]);
                        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
                        let environment = command.get_envs().collect::<BTreeMap<_, _>>();
                        assert_eq!(
                            environment.get(std::ffi::OsStr::new("RUSTC_WORKSPACE_WRAPPER")),
                            Some(&Some(std::ffi::OsStr::new("shim")))
                        );
                        assert!(environment.get(std::ffi::OsStr::new(WRAPPER_VAR)).is_some_and(Option::is_some));
                        assert_eq!(
                            environment.get(std::ffi::OsStr::new(INNER_WRAPPER_VAR)).copied(),
                            inner_key.map(|_| Some(std::ffi::OsStr::new("inner")))
                        );
                        Ok(output(true, b"not a Cargo message\n", b""))
                    },
                )
                .expect("a successful empty stream is valid");
                assert!(result.units.is_empty());
            }
        }
        let error = gather_with(
            Path::new("Cargo.toml"),
            &[],
            Path::new("target"),
            false,
            |_| None,
            || Err(ohno::app_err!("setup failed")),
            |_| panic!("setup failure stops Cargo"),
        )
        .expect_err("setup errors propagate");
        assert!(error.to_string().contains("setup failed"), "{error}");
        let error = gather_with(
            Path::new("Cargo.toml"),
            &[],
            Path::new("target"),
            false,
            |_| None,
            || Ok("shim".into()),
            |_| Err(std::io::Error::other("spawn failed")),
        )
        .expect_err("spawn errors propagate");
        assert!(
            error
                .to_string()
                .contains("failed to run `cargo check` to collect compile evidence"),
            "{error}"
        );
        let error = gather_with(
            Path::new("Cargo.toml"),
            &[],
            Path::new("target"),
            false,
            |_| None,
            || Ok("shim".into()),
            |_| Ok(output(false, b"", b"compiler failed")),
        )
        .expect_err("unsuccessful Cargo exits propagate");
        assert!(error.to_string().contains("compiler failed"), "{error}");
        let error = wrapper_executable(Err(std::io::Error::other("no executable")), || {
            panic!("lookup failure stops configuration discovery")
        })
        .expect_err("executable lookup errors propagate");
        assert!(
            error
                .to_string()
                .contains("failed to locate this executable to use as the rustc wrapper"),
            "{error}"
        );
        wrapper_executable(Ok("shim".into()), || Err(ohno::app_err!("configuration failed"))).expect_err("configuration errors propagate");
    }

    #[test]
    fn configuration_discovery_preserves_filenames_precedence_and_every_error_boundary() {
        let directory = tempfile::tempdir().expect("configuration fixture exists");
        let current = directory.path().join("child");
        let home = directory.path().join("home");
        let paths = cargo_config_paths_with(&current, Some(home.clone()));
        let mut expected = current
            .ancestors()
            .flat_map(|ancestor| [ancestor.join(".cargo").join("config.toml"), ancestor.join(".cargo").join("config")])
            .collect::<Vec<_>>();
        expected.extend([home.join("config.toml"), home.join("config")]);
        assert_eq!(paths, expected);
        let error = ensure_no_configured_workspace_wrapper_with(Err(std::io::Error::other("cwd unavailable")), |_| {
            panic!("cwd failure stops discovery")
        })
        .expect_err("cwd errors propagate");
        assert!(
            error
                .to_string()
                .contains("failed to locate the current directory for Cargo configuration discovery"),
            "{error}"
        );
        let config = directory.path().join("config");
        for contents in [
            b"\xff".as_slice(),
            b"not valid toml ]".as_slice(),
            b"[build]\nrustc-workspace-wrapper='wrapper'\n".as_slice(),
        ] {
            fs::write(&config, contents).expect("configuration fixture is writable");
            let error =
                ensure_no_configured_workspace_wrapper_with(Ok(current.clone()), |_| vec![directory.path().join("absent"), config.clone()])
                    .expect_err("read, parse, and configured-wrapper errors propagate");
            assert!(error.to_string().contains(config.to_string_lossy().as_ref()), "{error}");
        }
        fs::write(&config, "[build]\nrustc-wrapper='outer'\n").expect("unrelated wrapper fixture exists");
        ensure_no_configured_workspace_wrapper_with(Ok(current.clone()), |_| vec![config.clone()])
            .expect("outer wrappers remain supported");
        for selected_key in ["CARGO_HOME", "HOME", "USERPROFILE"] {
            let selected = cargo_home_with(&current, |key| (key == selected_key).then(|| home.clone().into_os_string()));
            assert_eq!(
                selected,
                Some(if selected_key == "CARGO_HOME" {
                    home.clone()
                } else {
                    home.join(".cargo")
                })
            );
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::borrow::Cow;
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};

    use super::{
        Evidence, Scope, cargo_home_in, cargo_or_default, evidence_rustc_arg, evidence_rustc_args, failure_diagnostics,
        has_workspace_wrapper_config, parse, reported_name, target_of, wrapper, wrapper_command, wrapper_with,
    };

    #[test]
    fn incomplete_target_shapes_are_ignored_without_panicking() {
        for message in [
            serde_json::json!({"manifest_path": "Cargo.toml"}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {}}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {"kind": []}}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {"kind": [false]}}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {"kind": ["lib"]}}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {"kind": ["lib"], "name": 7}}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {"kind": ["lib"], "name": "fixture"}}),
            serde_json::json!({"manifest_path": "Cargo.toml", "target": {"kind": ["lib"], "name": "fixture", "src_path": 7}}),
        ] {
            assert!(target_of(&message).is_none(), "{message}");
        }
    }

    #[test]
    fn diagnostic_names_validate_every_optional_component_and_normalize_hyphens() {
        for message in [
            serde_json::json!({}),
            serde_json::json!({"message": {}}),
            serde_json::json!({"message": {"message": false}}),
            serde_json::json!({"message": {"message": "extern crate `unterminated"}}),
        ] {
            assert_eq!(reported_name(&message), None, "{message}");
        }
        assert_eq!(
            reported_name(&serde_json::json!({"message": {"message": "extern crate `hyphen-name` is unused"}})),
            Some("hyphen_name".to_owned())
        );
    }

    #[test]
    fn ignored_messages_do_not_stop_later_artifacts_and_json_errors_have_context() {
        let evidence = parse(
            "{\"reason\":\"compiler-artifact\"}\n\
             {\"reason\":\"compiler-artifact\",\"manifest_path\":\"Cargo.toml\",\
              \"target\":{\"kind\":[\"lib\"],\"name\":\"last\",\"src_path\":\"src/lib.rs\"}}\n",
        )
        .expect("missing target fields are ignorable");
        assert_eq!(evidence.units.values().copied().sum::<usize>(), 1);
        let error = parse("{broken").expect_err("invalid JSON is an error");
        assert!(error.to_string().contains("cargo emitted a line that is not valid JSON"), "{error}");
    }

    #[test]
    fn either_workspace_wrapper_environment_key_is_detected_independently() {
        for key in ["RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"] {
            assert!(
                has_workspace_wrapper_config(&format!("[env]\n{key} = \"wrapper\"\n")).expect("valid config"),
                "{key}"
            );
        }
        for key in ["OTHER", "RUSTC_WRAPPER"] {
            assert!(
                !has_workspace_wrapper_config(&format!("[env]\n{key} = \"wrapper\"\n")).expect("valid config"),
                "{key}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "uses filesystem paths and attempts to spawn a missing compiler")]
    fn compiler_wrapper_missing_and_invalid_executables_return_contextual_errors() {
        let missing = wrapper(&[]).expect_err("a missing compiler path is an error");
        assert!(
            missing.to_string().contains("rustc wrapper was invoked without a compiler path"),
            "{missing}"
        );
        let directory = tempfile::TempDir::new().expect("test workspace can be created");
        let absent = directory.path().join("not-an-executable").into_os_string();
        let failed = wrapper(&[absent]).expect_err("an absent executable is an error");
        assert!(
            failed.to_string().contains("failed to run rustc from the compile-evidence wrapper"),
            "{failed}"
        );
    }

    #[test]
    fn cargo_target_kinds_select_the_right_dependency_evidence() {
        let manifest = Path::new("Cargo.toml");
        for (kind, plain, development, build) in [
            ("lib", true, false, false),
            ("rlib", true, false, false),
            ("dylib", true, false, false),
            ("cdylib", true, false, false),
            ("staticlib", true, false, false),
            ("proc-macro", true, false, false),
            ("bin", true, false, false),
            ("test", false, true, false),
            ("bench", false, true, false),
            ("example", false, true, false),
            ("custom-build", false, false, true),
            ("unknown", false, false, false),
        ] {
            let artifact = serde_json::json!({
                "reason": "compiler-artifact",
                "manifest_path": "Cargo.toml",
                "target": {"kind": [kind], "name": "fixture", "src_path": "src/lib.rs"},
            });
            let evidence = parse(&artifact.to_string()).expect("valid Cargo artifact JSON");

            assert_eq!(evidence.used_by_plain_unit(manifest, "dep", true), plain, "{kind}");
            assert_eq!(
                evidence.used_by_any_unit(manifest, "dep", Scope::DevelopmentOnly),
                development,
                "{kind}"
            );
            assert_eq!(evidence.used_by_build_script(manifest, "dep"), build, "{kind}");
        }
    }

    #[test]
    fn cargo_selection_honors_an_override_and_has_a_default() {
        assert_eq!(cargo_or_default(Some("custom".into())), "custom");
        assert_eq!(cargo_or_default(None), "cargo");
    }

    #[test]
    fn compiler_wrapper_chains_an_existing_wrapper() {
        let rustc = OsString::from("rustc");
        let direct = wrapper_command(None, &rustc);
        assert_eq!(direct.get_program(), "rustc");
        assert_eq!(direct.get_args().count(), 0);

        let chained = wrapper_command(Some("sccache".into()), &rustc);
        assert_eq!(chained.get_program(), "sccache");
        assert_eq!(chained.get_args().collect::<Vec<_>>(), ["rustc"]);
    }

    #[test]
    fn compiler_wrapper_keeps_unused_extern_diagnostics_visible() {
        for (input, expected) in [
            (
                "--json=diagnostic-rendered-ansi,artifacts,future-incompat,unused-externs-silent",
                Some("--json=diagnostic-rendered-ansi,artifacts,future-incompat"),
            ),
            ("--json=artifacts,unused-externs", Some("--json=artifacts")),
            ("--json=unused-externs-silent", None),
            ("--json=", None),
            ("--cfg=unused-externs-silent", Some("--cfg=unused-externs-silent")),
        ] {
            assert_eq!(evidence_rustc_arg(&OsString::from(input)).as_deref(), expected.map(OsStr::new));
        }
        for input in ["--extern=dep=/path/libdep.rlib", "--json=artifacts"] {
            let arg = OsString::from(input);
            assert!(matches!(evidence_rustc_arg(&arg), Some(Cow::Borrowed(value)) if value == arg.as_os_str()));
        }
    }

    #[test]
    fn compiler_wrapper_filters_the_complete_json_argument_stream() {
        for (input, expected) in [
            (
                vec![
                    "--cfg",
                    "custom",
                    "--json",
                    "diagnostic-rendered-ansi,unused-externs,artifacts,unused-externs-silent",
                    "--extern=dep=/path/libdep.rlib",
                    "--json=unused-externs",
                ],
                vec![
                    "--cfg",
                    "custom",
                    "--json=diagnostic-rendered-ansi,artifacts",
                    "--extern=dep=/path/libdep.rlib",
                ],
            ),
            (
                vec!["--json", "unused-externs-silent", "--crate-name", "fixture"],
                vec!["--crate-name", "fixture"],
            ),
            (vec!["--json", "artifacts"], vec!["--json", "artifacts"]),
            (vec!["--json", ""], vec![]),
            (vec!["--json"], vec!["--json"]),
            (vec!["--json", "unknown-option"], vec!["--json", "unknown-option"]),
        ] {
            let args: Vec<OsString> = input.into_iter().map(OsString::from).collect();
            let expected: Vec<OsString> = expected.into_iter().map(OsString::from).collect();
            assert_eq!(
                evidence_rustc_args(&args).into_iter().map(Cow::into_owned).collect::<Vec<_>>(),
                expected,
                "compiler arguments: {args:?}"
            );
        }
    }

    #[test]
    fn compiler_wrapper_json_modes_preserve_unused_dependency_evidence() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt as _;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt as _;

        const MESSAGES: &str = concat!(
            "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"Cargo.toml\",",
            "\"target\":{\"kind\":[\"bin\"],\"name\":\"fixture\",\"src_path\":\"src/main.rs\"}}\n",
            "{\"reason\":\"compiler-message\",\"manifest_path\":\"Cargo.toml\",",
            "\"target\":{\"kind\":[\"bin\"],\"name\":\"fixture\",\"src_path\":\"src/main.rs\"},",
            "\"message\":{\"code\":{\"code\":\"unused_crate_dependencies\"},\"message\":\"extern crate `dead` is unused\"}}\n"
        );
        for notification in ["unused-externs", "unused-externs-silent"] {
            for json_args in [
                vec![format!("--json={notification}")],
                vec!["--json".to_owned(), notification.to_owned()],
            ] {
                let mut compiler_args = vec![OsString::from("scripted-rustc"), "--cfg".into(), "custom_evidence".into()];
                compiler_args.extend(json_args.into_iter().map(OsString::from));
                compiler_args.extend(["--extern=dead=libdead.rlib".into(), "--extern=used=libused.rlib".into()]);
                let mut evidence = None;
                let code = wrapper_with(&compiler_args, None, |command| {
                    assert_eq!(command.get_program(), "scripted-rustc");
                    assert_eq!(
                        command.get_args().collect::<Vec<_>>(),
                        [
                            "--cfg",
                            "custom_evidence",
                            "--extern=dead=libdead.rlib",
                            "--extern=used=libused.rlib",
                            "--force-warn",
                            "unused_crate_dependencies",
                        ]
                    );
                    assert_eq!(command.get_envs().collect::<Vec<_>>(), [(OsStr::new(super::WRAPPER_VAR), None)]);
                    evidence = Some(parse(MESSAGES).expect("scripted Cargo diagnostics are valid"));
                    Ok(super::ExitStatus::from_raw(0))
                })
                .expect("scripted compiler invocation succeeds");
                assert_eq!(code, super::ExitCode::SUCCESS);
                let evidence = evidence.expect("the wrapper must invoke the scripted compiler");
                assert!(!evidence.used_by_any_unit(Path::new("Cargo.toml"), "dead", Scope::Always));
                assert!(evidence.used_by_any_unit(Path::new("Cargo.toml"), "used", Scope::Always));
            }
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn compiler_wrapper_preserves_non_utf8_json_values() {
        #[cfg(unix)]
        let value = {
            use std::os::unix::ffi::OsStringExt as _;
            OsString::from_vec(vec![0xff])
        };
        #[cfg(windows)]
        let value = {
            use std::os::windows::ffi::OsStringExt as _;
            OsString::from_wide(&[0xd800])
        };
        let args = vec!["--json".into(), value, "--crate-name".into(), "fixture".into()];
        assert_eq!(
            evidence_rustc_args(&args).into_iter().map(Cow::into_owned).collect::<Vec<_>>(),
            args
        );
    }

    #[test]
    fn configured_workspace_wrappers_are_detected() {
        assert!(has_workspace_wrapper_config("build.rustc-workspace-wrapper = \"workspace-wrapper\"\n").expect("configuration is valid"));
        assert!(
            has_workspace_wrapper_config("[env]\nCARGO_BUILD_RUSTC_WORKSPACE_WRAPPER = \"workspace-wrapper\"\n")
                .expect("configuration is valid")
        );
        assert!(!has_workspace_wrapper_config("build.rustc-wrapper = \"outer-wrapper\"\n").expect("configuration is valid"));
        has_workspace_wrapper_config("[build").expect_err("malformed Cargo configuration must fail");
    }

    #[test]
    fn cargo_home_follows_cargo_environment_precedence() {
        let current = Path::new("workspace");
        let absolute = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            cargo_home_in(current, Some("relative-home".into()), None, None),
            Some(current.join("relative-home"))
        );
        assert_eq!(
            cargo_home_in(current, Some(absolute.clone().into()), Some("ignored".into()), None),
            Some(absolute)
        );
        assert_eq!(
            cargo_home_in(current, None, Some("home".into()), Some("profile".into())),
            Some(PathBuf::from("home").join(".cargo"))
        );
        assert_eq!(
            cargo_home_in(current, None, None, Some("profile".into())),
            Some(PathBuf::from("profile").join(".cargo"))
        );
        assert_eq!(
            cargo_home_in(current, Some(OsString::new()), Some("home".into()), None),
            Some(PathBuf::from("home").join(".cargo"))
        );
        assert_eq!(
            cargo_home_in(current, None, Some(OsString::new()), Some("profile".into())),
            Some(PathBuf::from("profile").join(".cargo"))
        );
        assert_eq!(cargo_home_in(current, None, None, None), None);
    }

    #[test]
    fn parser_rejects_malformed_json_messages() {
        parse("{not json").expect_err("malformed JSON must be rejected");
    }

    #[test]
    fn parser_ignores_non_messages_and_unknown_targets() {
        let evidence = parse(
            "not json\n\
             {\"reason\":\"compiler-artifact\",\"manifest_path\":\"Cargo.toml\",\
             \"target\":{\"kind\":[\"unknown\"],\"name\":\"fixture\",\"src_path\":\"src/lib.rs\"}}\n\
             {\"reason\":\"build-script-executed\",\"manifest_path\":\"Cargo.toml\",\
             \"target\":{\"kind\":[\"lib\"],\"name\":\"fixture\",\"src_path\":\"src/lib.rs\"}}\n",
        )
        .expect("unknown target kinds are ignored");

        assert!(evidence.units.is_empty());
    }

    #[test]
    fn parser_counts_units_and_matching_lint_reports() {
        let target = "\"manifest_path\":\"Cargo.toml\",\"target\":{\"kind\":[\"lib\"],\"name\":\"fixture\",\"src_path\":\"src/lib.rs\"}";
        let evidence = parse(&format!(
            "{{\"reason\":\"compiler-artifact\",{target}}}\n\
             {{\"reason\":\"compiler-message\",{target},\"message\":{{\"code\":{{\"code\":\"unused_crate_dependencies\"}},\
             \"message\":\"warning: extern crate `unused` is unused\"}}}}\n"
        ))
        .expect("compiler messages are parsed");

        assert!(!evidence.units.is_empty());
        assert!(!evidence.used_by_any_unit(Path::new("Cargo.toml"), "unused", Scope::Always));
    }

    fn unit(kind: &str, src_path: &str, unused: &[&str]) -> String {
        let target = serde_json::json!({"kind": [kind], "name": "fixture", "src_path": src_path});
        let mut messages = Vec::new();
        for name in unused {
            let diagnostic = serde_json::json!({
                "reason": "compiler-message",
                "manifest_path": "Cargo.toml",
                "target": target,
                "message": {
                    "code": {"code": "unused_crate_dependencies"},
                    "message": format!("extern crate `{name}` is unused"),
                },
            });
            messages.push(diagnostic.to_string());
        }
        let artifact = serde_json::json!({"reason": "compiler-artifact", "manifest_path": "Cargo.toml", "target": target});
        messages.push(artifact.to_string());
        format!("{}\n", messages.join("\n"))
    }

    #[test]
    fn plain_evidence_preserves_use_across_feature_split_units() {
        let manifest = Path::new("Cargo.toml");
        for kind in ["lib", "bin"] {
            let evidence = parse(
                &[
                    unit(kind, "src/main.rs", &["production", "dead"]),
                    unit(kind, "src/main.rs", &["dead"]),
                ]
                .concat(),
            )
            .expect("scripted Cargo JSON is valid");

            assert!(evidence.used_by_plain_unit(manifest, "production", true), "{kind}");
            assert!(!evidence.used_by_plain_unit(manifest, "production", false), "{kind}");
            assert!(!evidence.used_by_plain_unit(manifest, "dead", true), "{kind}");
            assert!(!evidence.used_by_plain_unit(manifest, "dead", false), "{kind}");
            assert!(evidence.used_by_plain_unit(manifest, "used", true), "{kind}");
            assert!(evidence.used_by_plain_unit(manifest, "used", false), "{kind}");
        }
    }

    #[test]
    fn feature_split_verdicts_preserve_development_unused_and_conditional_findings() {
        use std::collections::BTreeSet;

        use crate::detect::declared_dependencies;
        use crate::doctests::DoctestEvidence;
        use crate::verdict::{Package, Verdict, judge};

        let first = unit("lib", "src/lib.rs", &["production", "dev_only", "dead", "optional", "targeted"]);
        let second = unit("lib", "src/lib.rs", &["dev_only", "dead"]);
        let development = unit("lib", "src/lib.rs", &["dead", "optional", "targeted"]);
        let plain = parse(&[first.as_str(), &second].concat()).expect("scripted default-target JSON is valid");
        let all = parse(&[first, second, development].concat()).expect("scripted all-targets JSON is valid");
        let manifest_path = PathBuf::from("Cargo.toml");
        let manifest = r#"
            [dependencies]
            production = "1"
            dev_only = "1"
            dead = "1"
            optional = { version = "1", optional = true }

            [target.'cfg(unix)'.dependencies]
            targeted = "1"
        "#
        .parse::<toml_edit::DocumentMut>()
        .expect("scripted dependency manifest is valid TOML");
        let package = Package {
            name: "fixture".to_owned(),
            version: "1.0.0".to_owned(),
            manifest_path: manifest_path.clone(),
            declared: declared_dependencies(&manifest),
            allowed: BTreeSet::new(),
            has_doctests: false,
        };
        let findings = judge(
            &[package],
            &BTreeSet::from([manifest_path]),
            &plain,
            &all,
            &DoctestEvidence::default(),
            &BTreeSet::new(),
        );

        assert_eq!(
            findings
                .iter()
                .map(|finding| (finding.name.as_str(), finding.verdict))
                .collect::<Vec<_>>(),
            [
                ("dev_only", Verdict::Misplaced),
                ("dead", Verdict::Unused),
                ("optional", Verdict::Misplaced),
                ("targeted", Verdict::Misplaced),
            ]
        );
    }

    #[test]
    fn same_named_library_and_binary_keep_dependency_evidence_separate() {
        let manifest = Path::new("Cargo.toml");
        // Cargo reports `bin` for a library declared with `crate-type = ["bin"]`.
        for lib_kind in ["lib", "bin"] {
            let plain_lib = unit(lib_kind, "src/lib.rs", &["bin_only", "misplaced", "dead"]);
            let plain_bin = unit("bin", "src/main.rs", &["lib_only", "misplaced", "dead"]);
            let test_lib = unit(lib_kind, "src/lib.rs", &["bin_only", "misplaced", "dead", "test_dep"]);
            let test_bin = unit("bin", "src/main.rs", &["lib_only", "dead"]);
            let plain = parse(&[plain_lib.as_str(), &plain_bin].concat()).expect("valid default-target evidence");
            let all = parse(&[plain_lib, plain_bin, test_lib, test_bin].concat()).expect("valid all-target evidence");

            assert!(
                plain.used_by_plain_unit(manifest, "bin_only", true),
                "the {lib_kind} library's warning must not hide binary use"
            );
            assert!(
                plain.used_by_plain_unit(manifest, "lib_only", true),
                "the binary's warning must not hide use by the {lib_kind} library"
            );
            assert!(!plain.used_by_plain_unit(manifest, "misplaced", true));
            assert!(all.used_by_any_unit(manifest, "misplaced", Scope::Always));
            assert!(!all.used_by_any_unit(manifest, "dead", Scope::Always));
            assert!(all.used_by_any_unit(manifest, "test_dep", Scope::DevelopmentOnly));
        }
    }

    #[test]
    fn development_scope_requires_a_second_code_unit() {
        let target = "\"manifest_path\":\"Cargo.toml\",\"target\":{\"kind\":[\"lib\"],\"name\":\"fixture\",\"src_path\":\"src/lib.rs\"}";
        let one = parse(&format!("{{\"reason\":\"compiler-artifact\",{target}}}\n")).expect("one unit is parsed");
        let two = parse(&format!(
            "{{\"reason\":\"compiler-artifact\",{target}}}\n{{\"reason\":\"compiler-artifact\",{target}}}\n"
        ))
        .expect("two units are parsed");

        assert!(!one.used_by_any_unit(Path::new("Cargo.toml"), "devdep", Scope::DevelopmentOnly));
        assert!(two.used_by_any_unit(Path::new("Cargo.toml"), "devdep", Scope::DevelopmentOnly));
    }

    #[test]
    fn unrelated_compiler_messages_are_not_unused_dependency_reports() {
        let target = "\"manifest_path\":\"Cargo.toml\",\"target\":{\"kind\":[\"lib\"],\"name\":\"fixture\",\"src_path\":\"src/lib.rs\"}";
        let evidence = parse(&format!(
            "{{\"reason\":\"compiler-artifact\",{target}}}\n\
             {{\"reason\":\"compiler-message\",{target},\"message\":{{\"code\":{{\"code\":\"dead_code\"}},\
             \"message\":\"warning: extern crate `dep` is unused\"}}}}\n"
        ))
        .expect("compiler messages are parsed");

        assert!(evidence.used_by_any_unit(Path::new("Cargo.toml"), "dep", Scope::Always));
    }

    #[test]
    fn malformed_unused_dependency_diagnostics_do_not_invent_a_dependency_name() {
        let evidence = parse(
            &serde_json::json!({
                "reason": "compiler-message",
                "manifest_path": "Cargo.toml",
                "target": {"kind": ["lib"], "name": "fixture", "src_path": "src/lib.rs"},
                "message": {
                    "code": {"code": "unused_crate_dependencies"},
                    "message": "extern crate name is missing its quotes"
                }
            })
            .to_string(),
        )
        .expect("a valid JSON diagnostic with no dependency name remains ignorable");
        assert_eq!(evidence.reports.len(), 0);
        assert!(!evidence.used_by_any_unit(Path::new("Cargo.toml"), "dep", Scope::Always));
    }
    #[test]
    fn missing_evidence_never_claims_use() {
        let evidence = Evidence::default();

        assert!(!evidence.used_by_plain_unit(Path::new("Cargo.toml"), "dep", true));
        assert!(!evidence.used_by_any_unit(Path::new("Cargo.toml"), "dep", Scope::Always));
        assert!(!evidence.used_by_build_script(Path::new("Cargo.toml"), "dep"));
    }

    #[test]
    fn diagnostic_names_are_read_only_from_the_expected_lint_shape() {
        let warning = serde_json::json!({"message": {"message": "warning: extern crate `my_dep` is unused"}});
        let malformed = serde_json::json!({"message": {"message": "warning without backticks"}});

        assert_eq!(reported_name(&warning).as_deref(), Some("my_dep"));
        assert_eq!(reported_name(&malformed), None);
        assert_eq!(reported_name(&serde_json::json!({})), None);
    }

    #[test]
    fn failed_builds_render_json_diagnostics_and_cargo_errors() {
        let stdout = concat!(
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"warning\",\"rendered\":\"warning: unused\\n\"}}\n",
            "{\"reason\":\"compiler-message\",\"message\":{\"level\":\"error\",\"rendered\":\"error: bad source\\n\"}}",
        )
        .as_bytes();

        assert_eq!(
            failure_diagnostics(stdout, b"cargo: build failed\n"),
            "error: bad source\ncargo: build failed"
        );
        assert_eq!(failure_diagnostics(b"", b"cargo failed"), "cargo failed");
        assert_eq!(failure_diagnostics(stdout, b""), "error: bad source");
        assert_eq!(failure_diagnostics(b"", b""), "cargo failed without diagnostics");
    }
}
