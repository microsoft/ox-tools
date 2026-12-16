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

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitCode, Output, Stdio};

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
        if let Some(diagnostic) = crate::attest::RecordStream::Compiler.record(line)?
            && diagnostic["$message_type"] == "diagnostic"
            && let Some(rendered) = diagnostic["rendered"].as_str()
        {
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
        let Some(event) = crate::attest::RecordStream::Suite.record(line)? else {
            continue;
        };
        match (event["type"].as_str(), event["event"].as_str()) {
            (Some("suite"), Some("started")) if listed.is_none() && suite.is_none() => {
                listed = Some(
                    event["test_count"]
                        .as_u64()
                        .and_then(|count| usize::try_from(count).ok())
                        .ok_or_else(|| ohno::app_err!("invalid rustdoc test count at suite start"))?,
                );
            }
            (Some("suite"), Some("ok")) if listed.is_some() && suite.is_none() => {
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
        let command = || -> Result<Command> {
            let mut command = doctest_command(
                recipe.manifest,
                &owner.cargo_spec(),
                &target,
                &shim,
                cargo.clone(),
                rustdoc.clone(),
                &capture,
            )?;
            if pending.is_none() {
                command.arg("--locked");
            }
            recipe.pin_profile(&mut command);
            Ok(command)
        };
        let (job, platforms) = if pending.is_some() {
            let (job, platforms) = crate::plan::ordinary_doctest_job(&mut command()?, &capture, packages, package_id)?;
            (job, Some(platforms))
        } else {
            let graph = crate::plan::run(
                command()?.args(["-Z", "unstable-options", "--unit-graph"]),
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
        let artifacts = compile_doctests(command()?, &target, packages, sources)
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

fn doctest_command(
    manifest_path: &Path,
    package_spec: &str,
    target_dir: &Path,
    shim_path: &Path,
    cargo: OsString,
    rustdoc: OsString,
    capture: &Path,
) -> Result<Command> {
    let mut command = Command::new(cargo);
    command
        .arg("test")
        .arg("--doc")
        .arg("--manifest-path")
        .arg(dunce::simplified(manifest_path))
        .arg("--package")
        .arg(package_spec)
        .arg("--all-features")
        .env("RUSTDOC", shim_path)
        .env(INNER_RUSTDOC_VAR, rustdoc)
        .env(CAPTURE_VAR, capture);
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, reason = "dispatch observes only var_os(...).is_some() for this marker and never reads its value")]
    command.env(RUSTDOC_WRAPPER_VAR, "1");
    crate::plan::isolate_cargo_build(&mut command, target_dir)?;
    Ok(command)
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

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
