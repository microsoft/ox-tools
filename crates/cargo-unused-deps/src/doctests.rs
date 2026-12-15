// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Doctest evidence, gathered by standing in for the compiler rustdoc uses.
//!
//! `--all-targets` never builds doctests, so no ordinary invocation reports the
//! dependencies they use. rustdoc does run the lint while compiling them, but
//! discards the compiler's stderr when compilation succeeds. It also allows the
//! compiler to be replaced, so this tool replaces it with itself: the shim runs
//! the real rustc with the lint enabled and keeps a copy of the diagnostics
//! rustdoc would have thrown away.

#[cfg(test)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
#[cfg(test)]
use std::process::ExitStatus;
use std::process::{Command, ExitCode, Output, Stdio};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use ohno::{AppError, IntoAppError};
use serde::{Deserialize, Serialize};

use crate::edges::{Applicability, Job, Observation, Phase};

type Result<T> = std::result::Result<T, AppError>;

/// Environment variable naming the file the shim appends its findings to.
///
/// Its presence is also what puts this binary into shim mode, since rustdoc
/// invokes a test builder as a bare rustc and passes no flag of our own.
pub const CAPTURE_VAR: &str = "CARGO_UNUSED_DEPS_CAPTURE";

/// Marks an invocation of this binary as Cargo's rustdoc executable.
pub const RUSTDOC_WRAPPER_VAR: &str = "CARGO_UNUSED_DEPS_RUSTDOC_WRAPPER";

/// Preserves a caller-selected rustdoc executable behind this tool's wrapper.
const INNER_RUSTDOC_VAR: &str = "CARGO_UNUSED_DEPS_INNER_RUSTDOC";

/// Distinguishes several shim invocations in one process.
#[cfg(test)]
static CAPTURE_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// What one package's doctests did and did not use.
#[derive(Debug, Default, Clone)]
#[cfg(test)]
pub struct PackageDoctests {
    /// How many doctests rustdoc compiled.
    compiled: usize,

    /// How many doctests reported each dependency unused.
    reports: BTreeMap<String, usize>,
}

/// Doctest evidence for a whole run, keyed by package manifest.
#[derive(Debug, Default)]
#[cfg(test)]
pub struct DoctestEvidence {
    /// Per-package findings.
    packages: BTreeMap<std::path::PathBuf, PackageDoctests>,
}

#[cfg(test)]
impl DoctestEvidence {
    /// Record one package's findings.
    pub fn insert(&mut self, package: std::path::PathBuf, doctests: PackageDoctests) {
        self.packages.insert(package, doctests);
    }

    /// Whether a doctest of `package` used `name`.
    ///
    /// Every doctest is a separate compilation with the dependency in scope, so
    /// the counting is the same as for targets: fewer reports than doctests
    /// means some doctest used it. Treating a single report as proof of disuse
    /// would convict a dependency that one example needs and the other 174 do
    /// not mention.
    pub fn used(&self, package: &Path, name: &str) -> bool {
        self.packages.get(package).is_some_and(|doctests| {
            let reports = doctests.reports.get(name).copied().unwrap_or_default();

            reports < doctests.compiled
        })
    }
}

/// Run as the compiler rustdoc invokes for doctests.
///
/// Execs the real rustc with the lint turned on, records what it reported, and
/// forwards both its diagnostics and its exit status so a failing doctest still
/// fails in the ordinary way.
///
/// # Errors
///
/// Returns an error when rustc cannot be launched or the capture file cannot be
/// written.
pub fn shim(args: &[OsString], capture: &Path) -> Result<ExitCode> {
    attest_shim(args, capture)
}

#[cfg(test)]
fn capture_compiler_output(capture: &Path, output: std::io::Result<Output>, diagnostics: &mut dyn std::io::Write) -> Result<ExitCode> {
    let output = output.into_app_err("failed to run rustc from the doctest shim")?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    record(capture, &stderr)?;

    // rustdoc reads the compiler's stderr to report a failing doctest, so it is
    // passed through rather than swallowed. The format was normalized to
    // human/no-color above because the capture parser and rustdoc both consume
    // those diagnostics.
    diagnostics
        .write_all(&output.stderr)
        .into_app_err("failed to forward rustc diagnostics")?;

    Ok(if output.status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Preserve compiler semantics while normalizing diagnostics for the parser.
fn stable_diagnostic_args(args: &[OsString]) -> Vec<OsString> {
    let mut kept = Vec::with_capacity(args.len());
    let mut skip_value = false;
    for arg in args {
        if skip_value {
            skip_value =
            // #[gamma::skip(assign_value.default, reason = "Default produces the same concrete false or None value as this assignment.", tag = "equivalent")]
            false;
            continue;
        }
        let text = arg.to_string_lossy();
        if matches!(text.as_ref(), "--error-format" | "--color" | "--json") {
            skip_value = true;
        } else if !text.starts_with("--error-format=") && !text.starts_with("--color=") && !text.starts_with("--json=") {
            kept.push(arg.clone());
        }
    }
    kept
}

/// Run as Cargo's rustdoc executable and install the doctest compiler shim.
pub fn rustdoc_wrapper(args: &[OsString]) -> Result<ExitCode> {
    attest_rustdoc(args)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compilation {
    pub id: String,
    pub cwd: std::path::PathBuf,
    pub args: Vec<String>,
    pub unused: std::collections::BTreeSet<String>,
    dep_info: Option<crate::attest::DepInfo>,
    success: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Coverage {
    pub job: Job,
    listed: usize,
    ignored: usize,
    completed: usize,
    expected_failures: Vec<String>,
    pub observed: Vec<Observation>,
}

impl Coverage {
    pub(super) fn validate(&self, app: &Applicability<'_>) -> Result<()> {
        let mut ids = std::collections::BTreeSet::new();
        if self.job.consumer.mode != "doctest"
            || self.ignored.checked_add(self.completed) != Some(self.listed)
            || self.observed.len().checked_add(self.expected_failures.len()) != Some(self.completed)
            || self
                .expected_failures
                .iter()
                .enumerate()
                .any(|(index, id)| *id != format!("failure-{index}"))
        {
            ohno::bail!("incomplete rustdoc coverage for {}", self.job.consumer.target.name);
        }
        for (index, observed) in self.observed.iter().enumerate() {
            if observed.phase != Phase::Doctests
                || observed.job != self.job
                || observed.id != format!("{index}")
                || !ids.insert(&observed.id)
            {
                ohno::bail!("invalid rustdoc compiler record {}", observed.id);
            }
            app.validate(observed)?;
        }
        Ok(())
    }
}

fn attest_shim(args: &[OsString], capture: &Path) -> Result<ExitCode> {
    use std::io::Write as _;

    let start = tempfile::Builder::new()
        .prefix("start-")
        .tempfile_in(capture)
        .into_app_err("cannot start doctest compiler attestation")?;
    let (_, start) = start.keep().into_app_err("cannot persist doctest compiler start")?;
    let basename = start
        .file_name()
        .expect("tempfile created a file with a generated basename")
        .to_string_lossy();
    let id = basename.as_ref();
    // Rustdoc writes shared cfg, extern and search options to a newline-delimited response file.
    let mut expanded = Vec::new();
    for arg in args {
        let arg = arg.to_str().ok_or_else(|| ohno::app_err!("non-Unicode doctest compiler option"))?;
        if let Some(path) = arg.strip_prefix('@') {
            let contents = std::fs::read_to_string(path).into_app_err("cannot read rustdoc compiler response file")?;
            if contents.lines().any(|option| option.starts_with('@')) {
                ohno::bail!("nested rustdoc compiler response file");
            }
            expanded.extend(contents.lines().map(OsString::from));
        } else {
            expanded.push(OsString::from(arg));
        }
    }
    let expanded = stable_diagnostic_args(&expanded);
    let strict = std::env::var_os(crate::attest::SOURCE_PROBE_VAR).is_some();
    let mut compiler = Command::new(selected_rustc(|key| std::env::var_os(key)));
    compiler
        .args(&expanded)
        .args(["--force-warn", crate::attest::LINT, "--error-format=json"]);
    let args = expanded.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
    if strict {
        // The unmerged rustdoc test builder supplies just the generated
        // snippet on stdin. All file prerequisites are still audited.
        if args.iter().filter(|arg| *arg == "-").count() != 1 {
            ohno::bail!("unsupported primary source in rustdoc test builder invocation");
        }
        let parent = capture.parent().ok_or_else(|| ohno::app_err!("missing doctest output directory"))?;
        let mut emit = OsString::from("--emit=dep-info=");
        emit.push(parent.join(format!("{id}.d")));
        if crate::attest::values(&args, "--emit")?.is_empty() {
            emit.push(",link");
        }
        compiler.arg(emit).arg("--json=artifacts");
    }
    let output = compiler
        .stdin(Stdio::inherit())
        .output()
        .into_app_err("cannot run doctest compiler")?;
    let cwd = std::env::current_dir().into_app_err("cannot resolve doctest compiler directory")?;
    let success = output.status.success();
    let diagnostics = crate::attest::diagnostic_stream(&output.stderr)?;
    let dep_info = if strict && success {
        Some(crate::attest::DepInfo::read(&diagnostics.dep_info, &cwd)?)
    } else {
        None
    };
    std::io::stdout()
        .write_all(&output.stdout)
        .into_app_err("cannot forward doctest compiler stdout")?;
    let mut stderr = std::io::stderr().lock();
    for line in std::str::from_utf8(&output.stderr)
        .into_app_err("doctest compiler output is not UTF-8")?
        .lines()
    {
        let diagnostic: serde_json::Value = serde_json::from_str(line).into_app_err("malformed doctest compiler diagnostic")?;
        if let Some(rendered) = diagnostic["rendered"].as_str() {
            stderr
                .write_all(rendered.as_bytes())
                .into_app_err("cannot forward doctest compiler diagnostics")?;
        }
    }
    if output.status.code().is_none_or(|code| !matches!(code, 0 | 1)) {
        ohno::bail!("doctest compiler terminated without a normal compile result");
    }
    let completion = Compilation {
        id: id.into(),
        args,
        unused: diagnostics.unused,
        dep_info,
        cwd,
        success,
    };
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(capture.join(format!("done-{id}")))
        .into_app_err("cannot complete doctest compiler attestation")?;
    serde_json::to_writer(file, &completion).into_app_err("cannot write doctest compiler record")?;
    Ok(if success { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn attest_rustdoc(args: &[OsString]) -> Result<ExitCode> {
    use std::io::Write as _;

    let capture = std::env::var_os(CAPTURE_VAR)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| ohno::app_err!("missing rustdoc capture directory"))?;
    let shim = std::env::current_exe().into_app_err("cannot resolve rustdoc test builder")?;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(capture.join("rustdoc-start"))
        .into_app_err("cannot record rustdoc start")?;
    let mut rustdoc = Command::new(tool_or_default(std::env::var_os(INNER_RUSTDOC_VAR), "rustdoc"));
    if std::env::var_os(crate::attest::SOURCE_PROBE_VAR).is_some() {
        rustdoc.env_remove(crate::evidence::WRAPPER_VAR).env_remove("RUSTC_WRAPPER");
    }
    let output = rustdoc
        .args(args)
        .args([
            "-Z",
            "unstable-options",
            "--no-run",
            "--merge-doctests=no",
            "--test-args=-Z unstable-options --format=json",
        ])
        .arg("--test-builder")
        .arg(shim)
        .env_remove(RUSTDOC_WRAPPER_VAR)
        .output()
        .into_app_err("cannot run rustdoc for compile-only evidence")?;
    std::io::stderr()
        .write_all(&output.stderr)
        .into_app_err("cannot forward rustdoc diagnostics")?;
    if !output.status.success() {
        std::io::stderr()
            .write_all(&output.stdout)
            .into_app_err("cannot forward rustdoc failure details")?;
        return Ok(ExitCode::FAILURE);
    }
    std::fs::write(capture.join("rustdoc-completed"), output.stdout).into_app_err("cannot record completed rustdoc results")?;
    Ok(ExitCode::SUCCESS)
}

#[derive(Deserialize)]
struct Suite {
    passed: usize,
    failed: usize,
    ignored: usize,
    measured: usize,
    filtered_out: usize,
}

fn suite_counts(results: &[u8]) -> Result<(usize, Suite)> {
    let mut listed = None;
    let mut suite = None;
    let mut finished = std::collections::BTreeMap::new();
    for line in std::str::from_utf8(results)
        .into_app_err("invalid rustdoc test results encoding")?
        .lines()
    {
        let event: serde_json::Value = serde_json::from_str(line).into_app_err("invalid rustdoc test event")?;
        match (event["type"].as_str(), event["event"].as_str()) {
            (Some("suite"), Some("started")) if listed.is_none() => {
                listed = event["test_count"].as_u64().and_then(|count| usize::try_from(count).ok());
            }
            (Some("suite"), Some("ok")) if suite.is_none() => {
                suite = Some(serde_json::from_value::<Suite>(event).into_app_err("invalid rustdoc test counts")?);
            }
            (Some("test"), Some("started" | "ok" | "ignored")) if listed.is_some() && suite.is_none() => {
                let name = event["name"]
                    .as_str()
                    .ok_or_else(|| ohno::app_err!("rustdoc test event is missing its name"))?;
                let state = event["event"].as_str();
                let prior = finished.insert(name.to_owned(), state == Some("started"));
                if (state == Some("started") && prior.is_some()) || (state != Some("started") && prior != Some(true)) {
                    ohno::bail!("incomplete or duplicated rustdoc test result");
                }
            }
            _ => ohno::bail!("unexpected rustdoc test event"),
        }
    }
    let (Some(listed), Some(suite)) = (listed, suite) else {
        ohno::bail!("rustdoc did not report complete compile-only test results");
    };
    if listed != finished.len()
        || finished.values().any(|pending| *pending)
        || suite.passed.checked_add(suite.ignored) != Some(listed)
        || suite.failed != 0
        || suite.filtered_out != 0
        || suite.measured != 0
    {
        ohno::bail!("inconsistent rustdoc test coverage");
    }
    Ok((listed, suite))
}

fn rustdoc_results(capture: &Path) -> Result<(usize, Suite, impl Iterator<Item = Compilation>)> {
    let (listed, suite) = suite_counts(&std::fs::read(capture.join("rustdoc-completed")).into_app_err("missing rustdoc completion")?)?;
    if !capture.join("rustdoc-start").is_file() {
        ohno::bail!("missing rustdoc start");
    }
    let mut started = std::collections::BTreeSet::new();
    let mut completed = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(capture).into_app_err("cannot enumerate doctest captures")? {
        let entry = entry.into_app_err("cannot read doctest capture entry")?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|name| ohno::app_err!("invalid doctest capture name: {name:?}"))?;
        if name.starts_with("start-") {
            started.insert(name);
        } else if let Some(id) = name.strip_prefix("done-") {
            let record: Compilation = serde_json::from_slice(&std::fs::read(entry.path()).into_app_err("cannot read doctest capture")?)
                .into_app_err("invalid doctest compiler completion")?;
            if record.id != id || completed.insert(record.id.clone(), record).is_some() {
                ohno::bail!("duplicate or mislabeled doctest compiler completion");
            }
        } else if !matches!(name.as_str(), "rustdoc-start" | "rustdoc-completed") {
            ohno::bail!("unexpected doctest record {name}");
        }
    }
    if !started.iter().eq(completed.keys()) || completed.len() != suite.passed {
        ohno::bail!("incomplete doctest compiler capture");
    }
    Ok((listed, suite, completed.into_values()))
}

fn compile_doctests(
    mut command: Command,
    target: &Path,
    packages: &crate::plan::Packages<'_>,
    sources: Option<&crate::audit::SourceInventory>,
) -> Result<Vec<crate::plan::Artifact>> {
    let compiler_capture = target.join("compiler-captures");
    if sources.is_some() {
        std::fs::create_dir_all(&compiler_capture).into_app_err("cannot create doctest prerequisite compiler capture directory")?;
        crate::plan::install_source_wrapper(&mut command, &compiler_capture)?;
    }
    let messages = crate::plan::run(command.arg("--message-format=json"), "`cargo test --doc`")?;
    let artifacts = crate::plan::artifacts(&messages)?;
    if let Some(sources) = sources {
        crate::plan::audit_compiler_sources(&artifacts, &compiler_capture, packages, sources)?;
    }
    Ok(artifacts)
}

pub(super) fn collect(
    recipe: &crate::plan::Recipe<'_>,
    workspace: &crate::Workspace,
    packages: &crate::plan::Packages<'_>,
    selected: &std::collections::BTreeSet<String>,
    app: &Applicability<'_>,
    pending: Option<&std::collections::BTreeSet<usize>>,
    sources: Option<&crate::audit::SourceInventory>,
) -> Result<(Vec<Coverage>, std::collections::BTreeSet<usize>)> {
    let mut coverage = Vec::new();
    let mut active = std::collections::BTreeSet::new();
    let rustdoc = selected_rustdoc()?;
    let shim = std::env::current_exe().into_app_err("cannot resolve rustdoc wrapper")?;
    let cargo = selected_cargo(|key| std::env::var_os(key));
    for package in packages.metadata.workspace_packages() {
        let package_id = &packages.ids[&package.id.repr];
        if !selected.contains(package_id) || !package.targets.iter().any(|target| target.doctest) {
            continue;
        }
        let owner = workspace
            .packages
            .iter()
            .find(|owner| owner.manifest_path == package.manifest_path.as_std_path())
            .ok_or_else(|| ohno::app_err!("missing doctest package selector"))?;
        let target = workspace
            .evidence_target_dir
            .path()
            .join("doctests")
            .join(owner.cargo_spec().replace(['[', ']'], "_"));
        let capture = target.join("captures");
        std::fs::create_dir_all(&capture).into_app_err("cannot create doctest capture directory")?;
        let command = || {
            let mut command = doctest_command(
                recipe.manifest,
                &owner.cargo_spec(),
                &target,
                &shim,
                cargo.clone(),
                rustdoc.clone(),
                &capture,
            );
            if pending.is_none() {
                command.arg("--locked");
            }
            recipe.pin_profile(&mut command);
            command
        };
        let (job, platforms) = if pending.is_some() {
            let (job, platforms) = crate::plan::ordinary_doctest_job(&mut command(), &capture, packages, package_id)?;
            (job, Some(platforms))
        } else {
            let graph = crate::plan::run(
                command().args(["-Z", "unstable-options", "--unit-graph"]),
                "Cargo doctest unit graph",
            )?;
            (crate::plan::doctest_job(&graph, packages, package_id)?, None)
        };
        let app = Applicability {
            platforms: platforms.as_ref(),
            ..*app
        };
        if let Some(pending) = pending {
            let mut eligible = false;
            for (index, declaration) in app.declarations.iter().enumerate() {
                if declaration.owner == *package_id
                    && crate::edges::Role::Doctest.admits(declaration.kind)
                    && app.active_for(declaration, job.consumer.platform.as_deref())?
                    && (!declaration.optional || !declaration.activators.is_disjoint(&job.consumer.features))
                {
                    if !declaration.optional {
                        active.insert(index);
                    }
                    eligible |= pending.contains(&index);
                }
            }
            if !eligible {
                continue;
            }
        }
        let artifacts = compile_doctests(command(), &target, packages, sources)
            .into_app_err(format!("failed while collecting doctest evidence for {}", package.name))?;
        let (listed, suite, completed) = rustdoc_results(&capture).into_app_err(format!("doctest results for {}", package.name))?;
        let mut observed = Vec::new();
        let mut expected_failures = Vec::new();
        // Because the enclosing rustdoc suite passed, a failed compiler process
        // here was expected by that test. The complete start/result join above
        // ensures a shim error cannot impersonate such a result.
        for record in completed {
            if record.success {
                if let Some(sources) = sources {
                    sources
                        .audit(record.dep_info.as_ref(), &record.cwd, None, package)
                        .into_app_err(format!("source evidence for doctest {} of {}", record.id, package.name))?;
                }
                observed.push(crate::plan::bind_doctest(&job, record, &artifacts, packages, &app)?);
            } else {
                expected_failures.push(format!("failure-{}", expected_failures.len()));
            }
        }
        crate::plan::canonicalize_observations(&mut observed);
        coverage.push(Coverage {
            job,
            listed,
            ignored: suite.ignored,
            completed: suite.passed,
            expected_failures,
            observed,
        });
    }
    coverage.sort_by(|left, right| left.job.cmp(&right.job));
    Ok((coverage, active))
}

#[cfg(test)]
fn rustdoc_wrapper_with(
    args: &[OsString],
    selected: Option<OsString>,
    executable: std::io::Result<std::path::PathBuf>,
    run: impl FnOnce(Command) -> std::io::Result<ExitStatus>,
) -> Result<ExitCode> {
    let rustdoc = tool_or_default(selected, "rustdoc");
    let shim = executable.into_app_err("failed to locate this executable to use as the doctest shim")?;
    let mut command = Command::new(rustdoc);
    command
        .args(args)
        .args(["-Z", "unstable-options", "--no-run", "--test-builder"])
        .arg(shim)
        .env_remove(RUSTDOC_WRAPPER_VAR)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = run(command).into_app_err("failed to run rustdoc from the doctest wrapper")?;

    Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Write the findings from one doctest to its own capture record.
///
/// The format is deliberately trivial -- a bare line to record that a doctest
/// compiled, and a `\tname` line per unused dependency -- because both writer
/// and reader live in this crate.
#[cfg(test)]
fn record(capture: &Path, stderr: &str) -> Result<()> {
    use std::io::Write as _;

    let mut lines = String::from("compiled\n");
    for name in stderr.lines().filter_map(unused_name) {
        lines.push('\t');
        lines.push_str(&name);
        lines.push('\n');
    }

    let sequence = next_capture_sequence(&CAPTURE_SEQUENCE);
    let record = capture.join(format!("{}-{sequence}.tsv", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&record)
        .into_app_err(format!("failed to create the doctest capture record {}", record.display()))?;

    file.write_all(lines.as_bytes())
        .into_app_err(format!("failed to write the doctest capture record {}", record.display()))
}

#[cfg(test)]
fn next_capture_sequence(sequence: &AtomicUsize) -> usize {
    sequence.fetch_add(1, Ordering::Relaxed)
}

/// The dependency named by one output line from rustc, if it is the lint.
#[cfg(test)]
fn unused_name(line: &str) -> Option<String> {
    let text = line.trim();
    if !text.starts_with("warning: extern crate ") && !text.starts_with("error: extern crate ") {
        return None;
    }

    let (_, after) = text.split_once('`')?;
    let (name, _) = after.split_once('`')?;

    Some(name.replace('-', "_"))
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "capture creation and tool execution are independently injectable I/O boundaries"
)]
fn gather_package_with(
    manifest_path: &Path,
    package_spec: &str,
    capture_name: &str,
    target_dir: &Path,
    shim_path: &Path,
    cargo: OsString,
    create: impl FnOnce(&Path) -> std::io::Result<()>,
    select_rustdoc: impl FnOnce() -> Result<OsString>,
    run: impl FnOnce(Command) -> std::io::Result<Output>,
) -> Result<PackageDoctests> {
    std::fs::create_dir_all(target_dir).into_app_err(format!("failed to create {}", target_dir.display()))?;

    let capture = target_dir.join(format!("doctests-{capture_name}"));
    clear_capture(&capture)?;
    create_capture(&capture, create)?;
    let rustdoc = select_rustdoc()?;

    let command = doctest_command(manifest_path, package_spec, target_dir, shim_path, cargo, rustdoc, &capture);
    let output = run(command).into_app_err("failed to run `cargo test --doc` to collect doctest evidence")?;

    if !output.status.success() {
        ohno::bail!(
            "`cargo test --doc` failed while collecting doctest evidence for {capture_name}:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    read_captures(&capture)
}

fn doctest_command(
    manifest_path: &Path,
    package_spec: &str,
    target_dir: &Path,
    shim_path: &Path,
    cargo: OsString,
    rustdoc: OsString,
    capture: &Path,
) -> Command {
    let mut command = Command::new(cargo);
    command
        .arg("test")
        .arg("--doc")
        .arg("--manifest-path")
        .arg(dunce::simplified(manifest_path))
        .arg("--package")
        .arg(package_spec)
        .arg("--all-features")
        .arg("--target-dir")
        .arg(dunce::simplified(target_dir))
        .env("RUSTDOC", shim_path)
        .env(INNER_RUSTDOC_VAR, rustdoc)
        .env(CAPTURE_VAR, capture);
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "dispatch observes only var_os(...).is_some() for this marker and never reads its value")]
    command.env(RUSTDOC_WRAPPER_VAR, "1");
    command
}

/// Resolve the rustdoc that ships with the active rustc before replacing it.
///
/// The sysroot is asked of rustc rather than of rustup because not every
/// toolchain is managed by rustup, and it keeps rustdoc from the same toolchain
/// as the compiler the shim runs.
pub(super) fn selected_rustdoc() -> Result<OsString> {
    selected_rustdoc_with(|key| std::env::var_os(key), |mut command| command.output())
}

fn selected_rustdoc_with(
    mut lookup: impl FnMut(&str) -> Option<OsString>,
    run: impl FnOnce(Command) -> std::io::Result<Output>,
) -> Result<OsString> {
    if let Some(rustdoc) = lookup("RUSTDOC") {
        return Ok(rustdoc);
    }
    let rustc = selected_rustc(lookup);
    let mut command = Command::new(rustc);
    command.args(["--print", "sysroot"]);
    let output = run(command).into_app_err("failed to ask rustc for its sysroot")?;
    rustdoc_in_sysroot(output.status.success(), &output.stdout, &output.stderr)
}

fn rustdoc_in_sysroot(success: bool, stdout: &[u8], stderr: &[u8]) -> Result<OsString> {
    if !success {
        ohno::bail!("rustc could not report its sysroot:\n{}", String::from_utf8_lossy(stderr).trim());
    }
    let sysroot = String::from_utf8_lossy(stdout).trim().to_owned();
    if sysroot.is_empty() {
        ohno::bail!("rustc reported an empty sysroot");
    }
    Ok(Path::new(&sysroot)
        .join("bin")
        .join(format!("rustdoc{}", std::env::consts::EXE_SUFFIX))
        .into_os_string())
}

/// Use an environment-selected tool or its conventional executable name.
fn tool_or_default(selected: Option<OsString>, default: &str) -> OsString {
    selected.unwrap_or_else(|| OsString::from(default))
}

fn selected_rustc(lookup: impl FnOnce(&str) -> Option<OsString>) -> OsString {
    tool_or_default(lookup("RUSTC"), "rustc")
}

fn selected_cargo(lookup: impl FnOnce(&str) -> Option<OsString>) -> OsString {
    tool_or_default(lookup("CARGO"), "cargo")
}

/// Remove stale captures from an earlier run.
#[cfg(test)]
fn clear_capture(capture: &Path) -> Result<()> {
    if capture.exists() {
        std::fs::remove_dir_all(capture).into_app_err(format!("failed to clear {}", capture.display()))?;
    }
    Ok(())
}

#[cfg(test)]
fn create_capture(capture: &Path, create: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<()> {
    create(capture).into_app_err(format!("failed to create {}", capture.display()))?;
    Ok(())
}

/// Read the capture file the shim wrote for one package.
#[cfg(test)]
fn read_captures(capture: &Path) -> Result<PackageDoctests> {
    if !capture.exists() {
        return Ok(PackageDoctests::default());
    }

    let entries = std::fs::read_dir(capture).into_app_err(format!("failed to read {}", capture.display()))?;
    read_capture_entries(capture, entries.map(|entry| entry.map(|entry| entry.path())))
}

#[cfg(test)]
fn read_capture_entries(capture: &Path, entries: impl IntoIterator<Item = std::io::Result<std::path::PathBuf>>) -> Result<PackageDoctests> {
    let mut doctests = PackageDoctests::default();
    for entry in entries {
        let path = entry.into_app_err(format!("failed to enumerate {}", capture.display()))?;
        let text = std::fs::read_to_string(&path).into_app_err(format!("failed to read {}", path.display()))?;
        for line in text.lines() {
            match line.strip_prefix('\t') {
                Some(name) => {
                    *doctests.reports.entry(name.to_owned()).or_default() += 1;
                }
                None => doctests.compiled += 1,
            }
        }
    }

    Ok(doctests)
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;
    use std::path::Path;

    use tempfile::TempDir;

    use super::{
        DoctestEvidence, PackageDoctests, capture_compiler_output, clear_capture, gather_package_with, read_captures, record,
        rustdoc_in_sysroot, rustdoc_wrapper_with, selected_cargo, selected_rustc, selected_rustdoc_with, stable_diagnostic_args,
        tool_or_default, unused_name,
    };

    fn compiler_output(success: bool, stdout: &str, stderr: &str) -> std::process::Output {
        std::process::Output {
            status: std::process::ExitStatus::from_raw((!success).into()),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn rustdoc_suites_reject_invalid_events_and_unfinished_compile_only_runs() {
        let start = r#"{"type":"suite","event":"started","test_count":1}"#;
        let started = r#"{"type":"test","event":"started","name":"src/lib.rs - sample (line 1)"}"#;
        let ended = r#"{"type":"test","event":"ok","name":"src/lib.rs - sample (line 1)"}"#;
        let finish = r#"{"type":"suite","event":"ok","passed":1,"failed":0,"ignored":0,"measured":0,"filtered_out":0}"#;
        for (events, expected) in [
            (vec![start, "{"], "invalid rustdoc test event"),
            (
                vec![start, r#"{"type":"suite","event":"ok","passed":false}"#],
                "invalid rustdoc test counts",
            ),
            (vec![start, r#"{"type":"test","event":"started"}"#], "missing its name"),
            (vec![start, ended, finish], "incomplete or duplicated"),
            (vec![start, started, started, ended, finish], "incomplete or duplicated"),
            (
                vec![start, started, r#"{"type":"test","event":"failed","name":"fixture"}"#],
                "unexpected rustdoc test event",
            ),
            (vec![start, started], "did not report complete"),
            (vec![start, started, finish], "inconsistent rustdoc test coverage"),
        ] {
            let error = super::suite_counts(events.join("\n").as_bytes()).err().unwrap();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let complete = [start, started, ended, finish].join("\n");
        assert_eq!(super::suite_counts(complete.as_bytes()).unwrap().0, 1);
    }

    #[test]
    fn rustdoc_capture_reader_validates_external_file_names_and_completion_identity() {
        use std::fs;

        let scope = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = scope.path();
        let failure = || super::rustdoc_results(root).err().unwrap().to_string();
        assert!(failure().contains("missing rustdoc completion"));
        let results = concat!(
            "{\"type\":\"suite\",\"event\":\"started\",\"test_count\":0}\n",
            "{\"type\":\"suite\",\"event\":\"ok\",\"passed\":0,\"failed\":0,\"ignored\":0,\"measured\":0,\"filtered_out\":0}\n",
        );
        fs::write(root.join("rustdoc-completed"), results).unwrap();
        assert!(failure().contains("missing rustdoc start"));
        fs::write(root.join("rustdoc-start"), "").unwrap();
        let path = root.join("done-start-case");
        fs::create_dir(&path).unwrap();
        assert!(failure().contains("cannot read doctest capture"));
        fs::remove_dir(&path).unwrap();
        fs::write(&path, "invalid json").unwrap();
        assert!(failure().contains("invalid doctest compiler completion"));
        fs::write(
            &path,
            r#"{"id":"start-unrelated","cwd":".","args":[],"unused":[],"success":true,"dep_info":null}"#,
        )
        .unwrap();
        assert!(failure().contains("mislabeled doctest compiler completion"));
        fs::remove_file(&path).unwrap();
        for (name, expected) in [
            ("unrelated", "unexpected doctest record"),
            ("start-unpaired", "incomplete doctest compiler capture"),
        ] {
            let path = root.join(name);
            fs::write(&path, "").unwrap();
            assert!(failure().contains(expected));
            fs::remove_file(&path).unwrap();
        }
        #[cfg(any(unix, windows))]
        {
            #[cfg(unix)]
            let name = {
                use std::os::unix::ffi::OsStringExt as _;
                std::ffi::OsString::from_vec(b"start-\xff".to_vec())
            };
            #[cfg(windows)]
            let name = {
                use std::os::windows::ffi::OsStringExt as _;
                std::ffi::OsString::from_wide(&[u16::from(b's'), 0xd800])
            };
            fs::write(root.join(name), "").unwrap();
            assert!(failure().contains("invalid doctest capture name"));
        }
    }

    #[test]
    fn compiler_capture_propagates_spawn_record_and_diagnostic_write_failures() {
        struct FailingWriter;
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("diagnostics denied"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let directory = TempDir::new().expect("test workspace exists");
        let error = capture_compiler_output(directory.path(), Err(std::io::Error::other("spawn denied")), &mut Vec::new())
            .expect_err("a compiler spawn failure is returned");
        assert!(error.to_string().contains("failed to run rustc from the doctest shim"), "{error}");
        let error = capture_compiler_output(
            &directory.path().join("missing"),
            Ok(compiler_output(true, "", "diagnostic")),
            &mut Vec::new(),
        )
        .expect_err("recording into a missing directory fails");
        assert!(error.to_string().contains("failed to create the doctest capture record"), "{error}");

        let error = capture_compiler_output(directory.path(), Ok(compiler_output(false, "", "diagnostic")), &mut FailingWriter)
            .expect_err("diagnostic forwarding failures are returned");
        assert!(error.to_string().contains("failed to forward rustc diagnostics"), "{error}");
        let mut forwarded = Vec::new();
        assert_eq!(
            capture_compiler_output(directory.path(), Ok(compiler_output(false, "", "compiler failure")), &mut forwarded)
                .expect("failed compilation is still a recorded result"),
            std::process::ExitCode::FAILURE,
        );
        assert_eq!(forwarded, b"compiler failure");
        assert_eq!(read_captures(directory.path()).expect("captures are readable").compiled, 2);
    }

    #[test]
    fn rustdoc_wrapper_preserves_tool_arguments_and_both_error_contexts() {
        let error = rustdoc_wrapper_with(&[], None, Err(std::io::Error::other("executable unavailable")), |_| {
            panic!("must not spawn")
        })
        .expect_err("current executable failure must propagate");
        assert!(
            error
                .to_string()
                .contains("failed to locate this executable to use as the doctest shim"),
            "{error}"
        );
        for selected in [None, Some(OsString::from("custom-rustdoc"))] {
            let expected = selected.clone().unwrap_or_else(|| "rustdoc".into());
            let error = rustdoc_wrapper_with(&["input.rs".into()], selected, Ok("shim".into()), |command| {
                assert_eq!(command.get_program(), expected);
                assert_eq!(
                    command.get_args().collect::<Vec<_>>(),
                    ["input.rs", "-Z", "unstable-options", "--no-run", "--test-builder", "shim"]
                );
                assert!(
                    command
                        .get_envs()
                        .any(|(key, value)| key == super::RUSTDOC_WRAPPER_VAR && value.is_none())
                );
                Err(std::io::Error::other("rustdoc unavailable"))
            })
            .expect_err("rustdoc spawn failure must propagate");
            assert!(
                error.to_string().contains("failed to run rustdoc from the doctest wrapper"),
                "{error}"
            );
        }
    }

    #[test]
    fn selected_tools_use_exact_environment_keys_and_conventional_defaults() {
        assert_eq!(
            selected_rustc(|key| {
                assert_eq!(key, "RUSTC");
                Some("custom-compiler".into())
            }),
            "custom-compiler"
        );
        assert_eq!(selected_rustc(|_| None), "rustc");
        assert_eq!(
            selected_cargo(|key| {
                assert_eq!(key, "CARGO");
                Some("custom-cargo".into())
            }),
            "custom-cargo"
        );
        assert_eq!(selected_cargo(|_| None), "cargo");
        assert_eq!(
            selected_rustdoc_with(
                |key| {
                    assert_eq!(key, "RUSTDOC");
                    Some("custom-doc".into())
                },
                |_| panic!("override needs no compiler")
            )
            .expect("explicit rustdoc is selected"),
            "custom-doc",
        );
        let error = selected_rustdoc_with(
            |key| match key {
                "RUSTDOC" => None,
                "RUSTC" => Some("custom-compiler".into()),
                _ => panic!("unexpected environment key: {key}"),
            },
            |command| {
                assert_eq!(command.get_program(), "custom-compiler");
                assert_eq!(command.get_args().collect::<Vec<_>>(), ["--print", "sysroot"]);
                Err(std::io::Error::other("compiler unavailable"))
            },
        )
        .expect_err("sysroot discovery failure is returned");
        assert!(error.to_string().contains("failed to ask rustc for its sysroot"), "{error}");
    }

    #[test]
    fn doctest_collection_returns_capture_creation_errors_before_selecting_or_spawning_tools() {
        let directory = TempDir::new().expect("the test owns its capture output directory");
        let target = directory.path().join("target");
        let capture = target.join("doctests-fixture");
        let created = std::cell::Cell::new(false);
        let error = gather_package_with(
            Path::new("Cargo.toml"),
            "[f]ixture",
            "fixture",
            &target,
            Path::new("shim"),
            "unused-cargo".into(),
            |path| {
                assert_eq!(path, capture);
                created.set(true);
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "capture creation denied"))
            },
            || panic!("capture creation failed before selecting rustdoc"),
            |_| panic!("capture creation failed before spawning Cargo"),
        )
        .unwrap_err();
        assert!(created.get(), "the error must come from capture creation");
        assert_eq!(error.message(), "capture creation denied");
        assert!(
            error.to_string().contains(&format!("failed to create {}", capture.display())),
            "{error}"
        );
        let cause = error
            .source()
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("the injected capture creation error is preserved");
        assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(cause.to_string(), "capture creation denied");
        assert!(target.is_dir());
    }

    #[test]
    fn doctest_collection_forwards_every_argument_and_error_stage() {
        let directory = TempDir::new_in(".").expect("test workspace exists in the current directory");
        let relative_workspace = Path::new(directory.path().file_name().expect("the test workspace has a generated name"));
        let target = relative_workspace.join("target");
        let error = gather_package_with(
            Path::new("Cargo.toml"),
            "[f]ixture",
            "fixture",
            &target,
            Path::new("shim"),
            "custom-cargo".into(),
            |path| fs::create_dir(path),
            || Ok("selected-rustdoc".into()),
            |command| {
                assert_eq!(command.get_program(), "custom-cargo");
                let expected: Vec<_> = [
                    "test",
                    "--doc",
                    "--manifest-path",
                    "Cargo.toml",
                    "--package",
                    "[f]ixture",
                    "--all-features",
                    "--target-dir",
                ]
                .into_iter()
                .map(std::ffi::OsStr::new)
                .chain([target.as_os_str()])
                .collect();
                assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
                let environment: std::collections::BTreeMap<_, _> = command
                    .get_envs()
                    .map(|(key, value)| (key.to_owned(), value.map(std::ffi::OsStr::to_owned)))
                    .collect();
                assert_eq!(environment.get(std::ffi::OsStr::new("RUSTDOC")), Some(&Some("shim".into())));
                assert_eq!(
                    environment.get(std::ffi::OsStr::new(super::INNER_RUSTDOC_VAR)),
                    Some(&Some("selected-rustdoc".into()))
                );
                assert!(
                    environment
                        .get(std::ffi::OsStr::new(super::RUSTDOC_WRAPPER_VAR))
                        .is_some_and(Option::is_some)
                );
                assert_eq!(
                    environment.get(std::ffi::OsStr::new(super::CAPTURE_VAR)),
                    Some(&Some(target.join("doctests-fixture").into_os_string()))
                );
                Err(std::io::Error::other("cargo unavailable"))
            },
        )
        .expect_err("cargo spawn errors must propagate");
        assert!(
            error
                .to_string()
                .contains("failed to run `cargo test --doc` to collect doctest evidence"),
            "{error}"
        );
        let error = gather_package_with(
            Path::new("Cargo.toml"),
            "[f]ixture",
            "fixture",
            &target,
            Path::new("shim"),
            "cargo".into(),
            |path| fs::create_dir(path),
            || Err(ohno::app_err!("rustdoc selection failed")),
            |_| panic!("must not run Cargo"),
        )
        .expect_err("rustdoc selection failure must propagate");
        assert!(error.to_string().contains("rustdoc selection failed"), "{error}");
        let blocked = directory.path().join("file");
        fs::write(&blocked, "").expect("blocking file exists");
        gather_package_with(
            Path::new("Cargo.toml"),
            "[f]ixture",
            "fixture",
            &blocked,
            Path::new("shim"),
            "cargo".into(),
            |path| fs::create_dir(path),
            || panic!("must not select rustdoc"),
            |_| panic!("must not run Cargo"),
        )
        .expect_err("target creation failure must propagate");
        fs::create_dir_all(&target).expect("target exists");
        fs::write(target.join("doctests-blocked"), "").expect("blocking capture exists");
        gather_package_with(
            Path::new("Cargo.toml"),
            "[b]locked",
            "blocked",
            &target,
            Path::new("shim"),
            "cargo".into(),
            |path| fs::create_dir(path),
            || panic!("must not select rustdoc"),
            |_| panic!("must not run Cargo"),
        )
        .expect_err("capture clear failure must propagate");
    }

    #[cfg(windows)]
    #[test]
    fn doctest_collection_simplifies_windows_cargo_paths_without_changing_capture_path() {
        use std::ffi::OsStr;

        let ordinary_target = Path::new(r"C:\ws\evidence\doctests");
        let verbatim_target = Path::new(r"\\?\C:\ws\evidence\doctests");
        let capture = verbatim_target.join("doctests-fixture");

        let command = super::doctest_command(
            Path::new(r"\\?\C:\ws\Cargo.toml"),
            "[f]ixture",
            verbatim_target,
            Path::new("shim"),
            "cargo".into(),
            "rustdoc".into(),
            &capture,
        );
        let args: Vec<_> = command.get_args().collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("--manifest-path"), OsStr::new(r"C:\ws\Cargo.toml")])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("--target-dir"), ordinary_target.as_os_str()])
        );
        assert_eq!(
            command.get_envs().find(|(key, _)| *key == OsStr::new(super::CAPTURE_VAR)),
            Some((OsStr::new(super::CAPTURE_VAR), Some(capture.as_os_str())))
        );
    }

    #[test]
    fn doctest_failure_names_the_package_not_the_cargo_pattern() {
        let directory = TempDir::new().expect("the test owns its capture output directory");
        let error = gather_package_with(
            Path::new("Cargo.toml"),
            "[f]ixture",
            "fixture",
            directory.path(),
            Path::new("shim"),
            "cargo".into(),
            |path| fs::create_dir(path),
            || Ok("rustdoc".into()),
            |_| Ok(compiler_output(false, "", "error: doctest compilation failed\n")),
        )
        .expect_err("an unsuccessful Cargo exit must propagate");
        assert_eq!(
            error.message(),
            "`cargo test --doc` failed while collecting doctest evidence for fixture:\nerror: doctest compilation failed"
        );
    }

    #[test]
    fn diagnostic_flag_forms_are_removed_without_touching_similar_inputs() {
        let args: Vec<OsString> = [
            "--color=always",
            "--color",
            "never",
            "--error-format",
            "json",
            "--json",
            "artifacts",
            "--error-format=human",
            "--json=diagnostic-short",
            "contains--color=always",
            "--colors=always",
            "input.rs",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(
            stable_diagnostic_args(&args),
            ["contains--color=always", "--colors=always", "input.rs"].map(OsString::from)
        );
    }

    #[test]
    fn malformed_lint_names_never_panic_or_accept_unrelated_diagnostics() {
        for text in [
            "error: unrelated `dep`",
            "warning: extern crate `unterminated",
            "error: extern crate `unterminated",
            "note: extern crate `dep` is unused",
        ] {
            assert_eq!(unused_name(text), None, "{text}");
        }
    }

    #[test]
    fn capture_paths_propagate_create_read_and_clear_failures() {
        let directory = TempDir::new().expect("test workspace can be created");
        let absent = directory.path().join("absent");
        let error = record(&absent, "").expect_err("a missing capture directory is an error");
        assert!(error.to_string().contains("failed to create the doctest capture record"), "{error}");
        let file = directory.path().join("file");
        fs::write(&file, "").expect("test file can be created");
        let error = read_captures(&file).expect_err("a file cannot be enumerated as a directory");
        assert!(error.to_string().contains("failed to read"), "{error}");
        let error = clear_capture(&file).expect_err("a file cannot be cleared as a directory");
        assert!(error.to_string().contains("failed to clear"), "{error}");
        let captures = directory.path().join("captures");
        fs::create_dir(&captures).expect("capture directory can be created");
        fs::create_dir(captures.join("not-a-record")).expect("invalid record can be created");
        let error = read_captures(&captures).expect_err("a directory cannot be read as record text");
        assert!(error.to_string().contains("failed to read"), "{error}");
    }

    #[test]
    fn capture_creation_and_entry_enumeration_errors_preserve_capture_context() {
        let capture = Path::new("capture");
        let error = super::create_capture(capture, |path| {
            assert_eq!(path, capture);
            Err(std::io::Error::other("creation failed"))
        })
        .expect_err("capture creation failures propagate");
        assert!(error.to_string().contains("failed to create capture"), "{error}");
        let error = super::read_capture_entries(capture, [Err(std::io::Error::other("entry unavailable"))])
            .expect_err("entry enumeration failures propagate");
        assert!(error.to_string().contains("failed to enumerate capture"), "{error}");
    }

    #[test]
    fn capture_sequence_uses_every_identifier_before_wrapping() {
        let sequence = std::sync::atomic::AtomicUsize::new(usize::MAX - 1);
        assert_eq!(super::next_capture_sequence(&sequence), usize::MAX - 1);
        assert_eq!(super::next_capture_sequence(&sequence), usize::MAX);
        assert_eq!(super::next_capture_sequence(&sequence), 0);
        assert_eq!(super::next_capture_sequence(&sequence), 1);
    }

    #[test]
    fn lint_diagnostics_yield_normalized_dependency_names() {
        assert_eq!(unused_name("warning: extern crate `my-dep` is unused"), Some("my_dep".to_owned()));
        assert_eq!(unused_name("error: extern crate `broken` is unused"), Some("broken".to_owned()));
        assert_eq!(unused_name("warning: something else"), None);
        assert_eq!(unused_name("warning: extern crate without backticks"), None);
    }

    #[test]
    fn diagnostic_flags_are_normalized_without_dropping_compiler_inputs() {
        let args = [
            "input.rs".into(),
            "--error-format=json".into(),
            "--color".into(),
            "always".into(),
            "--json=diagnostic-rendered-ansi".into(),
            "--cfg".into(),
            "feature=\"x\"".into(),
        ];

        assert_eq!(
            stable_diagnostic_args(&args),
            [OsString::from("input.rs"), OsString::from("--cfg"), OsString::from("feature=\"x\"")]
        );
    }

    #[test]
    fn captures_count_each_compilation_and_report() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("capture");
        fs::create_dir(&path).expect("failed to create capture dir");

        record(
            &path,
            "warning: extern crate `unused` is unused\nwarning: extern crate `also-unused` is unused",
        )
        .expect("first capture is recorded");
        record(&path, "warning: extern crate `unused` is unused").expect("second capture is recorded");

        let captures = read_captures(&path).expect("captures are readable");
        assert_eq!(captures.compiled, 2);
        assert_eq!(captures.reports.get("unused"), Some(&2));
        assert_eq!(captures.reports.get("also_unused"), Some(&1));
    }

    #[test]
    fn a_missing_capture_is_empty() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let captures = read_captures(&dir.path().join("missing.tsv")).expect("a missing capture is valid");

        assert_eq!(captures.compiled, 0);
        assert!(captures.reports.is_empty());
    }

    #[test]
    fn stale_captures_are_cleared() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("capture");
        fs::create_dir(&path).expect("failed to create capture dir");
        fs::write(path.join("stale.tsv"), "stale").expect("failed to seed capture");

        clear_capture(&path).expect("capture is cleared");
        assert!(!path.exists());
        clear_capture(&path).expect("an absent capture is already clear");
    }

    #[test]
    fn tool_selection_honors_an_override_and_has_a_default() {
        assert_eq!(tool_or_default(Some("custom".into()), "rustc"), "custom");
        assert_eq!(tool_or_default(None, "rustc"), "rustc");
    }

    #[test]
    fn rustdoc_is_found_in_a_nonempty_sysroot() {
        let failed = rustdoc_in_sysroot(false, b"", b"no toolchain").expect_err("a failed rustc invocation is an error");
        assert!(failed.to_string().contains("no toolchain"), "unexpected error: {failed}");
        rustdoc_in_sysroot(true, b"  \n", b"").expect_err("an empty sysroot is an error");
        assert_eq!(
            rustdoc_in_sysroot(true, b"toolchain\n", b"").expect("a sysroot is valid"),
            Path::new("toolchain")
                .join("bin")
                .join(format!("rustdoc{}", std::env::consts::EXE_SUFFIX))
                .into_os_string()
        );
    }

    #[test]
    fn doctest_use_requires_fewer_reports_than_compilations() {
        let mut evidence = DoctestEvidence::default();
        evidence.insert(
            "fixture/Cargo.toml".into(),
            PackageDoctests {
                compiled: 2,
                reports: [("sometimes".to_owned(), 1), ("never".to_owned(), 2)].into_iter().collect(),
            },
        );

        assert!(evidence.used(Path::new("fixture/Cargo.toml"), "sometimes"));
        assert!(!evidence.used(Path::new("fixture/Cargo.toml"), "never"));
        assert!(!evidence.used(Path::new("missing/Cargo.toml"), "sometimes"));
    }

    #[test]
    fn malformed_capture_text_is_still_counted_conservatively() {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("capture");
        fs::create_dir(&path).expect("failed to create capture dir");
        fs::write(path.join("record.tsv"), "compiled\n\tunused\n").expect("failed to seed capture");

        let captures = read_captures(&path).expect("capture is readable");
        assert_eq!(captures.compiled, 1);
        assert_eq!(captures.reports.get("unused"), Some(&1));
    }
}
