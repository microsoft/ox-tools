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

use crate::edges::{Applicability, Job, Observation};

type Result<T> = std::result::Result<T, AppError>;

/// Environment variable naming the directory the shim records its start and
/// result files in.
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
/// Returns an error when rustc cannot be launched or the capture directory cannot
/// be written.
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
    success: bool,
}

#[derive(Debug)]
pub(super) struct Coverage {
    pub job: Job,
    pub observed: Vec<Observation>,
}

fn attest_shim(args: &[OsString], capture: &Path) -> Result<ExitCode> {
    attest_shim_with(
        args,
        capture,
        Command::new(selected_rustc(|key| std::env::var_os(key))),
        |mut compiler| compiler.stdin(Stdio::inherit()).output(),
        std::env::current_dir,
        &mut std::io::stdout(),
        &mut std::io::stderr().lock(),
    )
}

/// Runs the doctest `compiler` through `run` with the lint forced, then judges, forwards and records its result in `capture`.
fn attest_shim_with(
    args: &[OsString],
    capture: &Path,
    mut compiler: Command,
    run: impl FnOnce(Command) -> std::io::Result<Output>,
    current_dir: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
) -> Result<ExitCode> {
    // The start file must outlive this process: the capture reader pairs it with the
    // `done-` record, and an unpaired start marks the capture incomplete.
    let start = tempfile::Builder::new()
        .prefix("start-")
        .disable_cleanup(true)
        .tempfile_in(capture)
        .into_app_err("cannot start doctest compiler attestation")?
        .path()
        .to_owned();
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
    compiler
        .args(&expanded)
        .args(["--force-warn", crate::attest::LINT, "--error-format=json"]);
    let args = expanded.iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
    let output = run(compiler).into_app_err("cannot run doctest compiler")?;
    let cwd = current_dir().into_app_err("cannot resolve doctest compiler directory")?;
    let completion = Compilation {
        id: id.into(),
        args,
        unused: std::collections::BTreeSet::new(),
        cwd,
        success: output.status.success(),
    };
    complete_shim(completion, &output, stdout, stderr, capture)
}

/// Judges the compiler's `output`, forwards it as rustdoc expects, and records `completion` in `capture`.
fn complete_shim(
    mut completion: Compilation,
    output: &Output,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    capture: &Path,
) -> Result<ExitCode> {
    completion.unused = crate::attest::diagnostic_stream(&output.stderr)?.unused;
    stdout
        .write_all(&output.stdout)
        .into_app_err("cannot forward doctest compiler stdout")?;
    // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "diagnostic_stream above already rejected non-UTF-8 compiler output, so this conversion cannot fail", tag = "equivalent")]
    let text = std::str::from_utf8(&output.stderr).into_app_err("doctest compiler output is not UTF-8")?;
    for line in text.lines() {
        // #[gamma::skip(try.propagate_to_unwrap, reason = "diagnostic_stream above already parsed every line with the same RecordStream::Compiler.record and returned its error, so this call cannot fail", tag = "equivalent")]
        let diagnostic = crate::attest::RecordStream::Compiler.record(line)?;
        if let Some(diagnostic) = diagnostic
            && diagnostic["$message_type"] == "diagnostic"
            && let Some(rendered) = diagnostic["rendered"].as_str()
        {
            stderr
                .write_all(rendered.as_bytes())
                .into_app_err("cannot forward doctest compiler diagnostics")?;
        }
    }
    // Exit 1 may be an expected compile-fail result; any other or absent status is abnormal and
    // must leave this doctest's completion unrecorded, so the capture stays incomplete.
    if output.status.code().is_none_or(|code| !matches!(code, 0 | 1)) {
        ohno::bail!("doctest compiler terminated without a normal compile result");
    }
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(capture.join(format!("done-{}", completion.id)))
        .into_app_err("cannot complete doctest compiler attestation")?;
    serde_json::to_writer(file, &completion).into_app_err("cannot write doctest compiler record")?;
    Ok(if completion.success { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn attest_rustdoc(args: &[OsString]) -> Result<ExitCode> {
    attest_rustdoc_with(
        args,
        |key| std::env::var_os(key),
        std::env::current_exe,
        |mut rustdoc| rustdoc.output(),
        &mut std::io::stderr(),
    )
}

/// Resolves the wrapper's environment through `lookup` and this executable through `current_exe`, then runs [`rustdoc_with`].
fn attest_rustdoc_with(
    args: &[OsString],
    lookup: impl Fn(&str) -> Option<OsString>,
    current_exe: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
    run: impl FnOnce(Command) -> std::io::Result<Output>,
    stderr: &mut impl std::io::Write,
) -> Result<ExitCode> {
    let capture = lookup(CAPTURE_VAR).map(std::path::PathBuf::from);
    let shim = current_exe().into_app_err("cannot resolve rustdoc test builder")?;
    rustdoc_with(args, capture, &shim, lookup(INNER_RUSTDOC_VAR), run, stderr)
}

/// Runs rustdoc compile-only through `run` with `shim` as its test builder and records its results in `capture`.
fn rustdoc_with(
    args: &[OsString],
    capture: Option<std::path::PathBuf>,
    shim: &Path,
    inner: Option<OsString>,
    run: impl FnOnce(Command) -> std::io::Result<Output>,
    stderr: &mut impl std::io::Write,
) -> Result<ExitCode> {
    let capture = capture.ok_or_else(|| ohno::app_err!("missing rustdoc capture directory"))?;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(capture.join("rustdoc-start"))
        .into_app_err("cannot record rustdoc start")?;
    let mut rustdoc = Command::new(tool_or_default(inner, "rustdoc"));
    rustdoc
        .args(args)
        .args([
            "-Z",
            "unstable-options",
            "--no-run",
            // Unmerged doctests give one compiler completion per passed doctest, which the
            // capture reader's count check relies on.
            "--merge-doctests=no",
            "--test-args=-Z unstable-options --format=json",
        ])
        .arg("--test-builder")
        .arg(shim)
        .env_remove(RUSTDOC_WRAPPER_VAR);
    let output = run(rustdoc).into_app_err("cannot run rustdoc for compile-only evidence")?;
    stderr
        .write_all(&output.stderr)
        .into_app_err("cannot forward rustdoc diagnostics")?;
    if !output.status.success() {
        stderr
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
            // A suite result is accepted only after a start, so no result exists before the first start.
            (Some("suite"), Some("started")) if listed.is_none() => {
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

fn rustdoc_results(capture: &Path) -> Result<impl Iterator<Item = Compilation>> {
    let (_, suite) = suite_counts(&std::fs::read(capture.join("rustdoc-completed")).into_app_err("missing rustdoc completion")?)?;
    if !capture.join("rustdoc-start").is_file() {
        ohno::bail!("missing rustdoc start");
    }
    // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "read_dir of the capture directory is the native call itself; it only fails when the directory cannot be listed, yet reading rustdoc-completed and finding rustdoc-start inside that same directory already succeeded just above, and denying list access without denying file reads is not portable. The record validation that follows is covered in-process by rustdoc_capture_records_report_unreadable_entries and the rustdoc_capture_reader tests.", tag = "native-boundary")]
    let entries = std::fs::read_dir(capture).into_app_err("cannot enumerate doctest captures")?;
    let entries = entries.map(|entry| entry.map(|entry| (entry.file_name(), entry.path())));
    rustdoc_records(suite.passed, entries)
}

/// Validates the capture directory `entries` (file name and path) and returns the completions of `passed` doctests.
fn rustdoc_records(
    passed: usize,
    entries: impl Iterator<Item = std::io::Result<(OsString, std::path::PathBuf)>>,
) -> Result<impl Iterator<Item = Compilation>> {
    let mut started = std::collections::BTreeSet::new();
    let mut completed = std::collections::BTreeMap::new();
    for entry in entries {
        let (name, path) = entry.into_app_err("cannot read doctest capture entry")?;
        let name = name
            .into_string()
            .map_err(|name| ohno::app_err!("invalid doctest capture name: {name:?}"))?;
        if name.starts_with("start-") {
            started.insert(name);
        } else if let Some(id) = name.strip_prefix("done-") {
            let record: Compilation = serde_json::from_slice(&std::fs::read(path).into_app_err("cannot read doctest capture")?)
                .into_app_err("invalid doctest compiler completion")?;
            if record.id != id || completed.insert(record.id.clone(), record).is_some() {
                ohno::bail!("duplicate or mislabeled doctest compiler completion");
            }
        } else if !matches!(name.as_str(), "rustdoc-start" | "rustdoc-completed") {
            ohno::bail!("unexpected doctest record {name}");
        }
    }
    if !started.iter().eq(completed.keys()) || completed.len() != passed {
        ohno::bail!("incomplete doctest compiler capture");
    }
    Ok(completed.into_values())
}

fn compile_doctests(mut command: Command) -> Result<Vec<crate::plan::Artifact>> {
    let messages = crate::plan::run(command.arg("--message-format=json"), "`cargo test --doc`")?;
    crate::plan::artifacts(&messages)
}

/// The steps of doctest collection that build Cargo commands, run them, or bind their real output.
trait DoctestSteps {
    /// The `cargo test --doc` invocation for the package selected by `package_spec`.
    fn command(&mut self, package_spec: &str, target_dir: &Path, capture: &Path) -> Result<Command>;

    /// Plans the doctest job of `package_id` by running `command`.
    fn plan(
        &mut self,
        command: Command,
        capture: &Path,
        packages: &crate::plan::Packages<'_>,
        package_id: &str,
    ) -> Result<(Job, crate::edges::Platforms)>;

    /// Compiles the doctests by running `command`.
    fn compile(&mut self, command: Command) -> Result<Vec<crate::plan::Artifact>>;

    /// Binds one doctest compilation to its planned `job`.
    fn bind(
        &mut self,
        job: &Job,
        record: Compilation,
        artifacts: &[crate::plan::Artifact],
        packages: &crate::plan::Packages<'_>,
        app: &Applicability<'_>,
    ) -> Result<Observation>;
}

/// Doctest collection through the real Cargo, rustdoc and this executable as their wrapper.
struct CargoDoctests<'a> {
    manifest: &'a Path,
    shim: &'a Path,
    cargo: OsString,
    rustdoc: OsString,
}

impl<'a> CargoDoctests<'a> {
    /// Selects the tools for `recipe` from the environment `lookup`, asking rustc through `run` for its sysroot when needed.
    fn new(
        recipe: &crate::plan::Recipe<'a>,
        mut lookup: impl FnMut(&str) -> Option<OsString>,
        run: impl FnOnce(Command) -> std::io::Result<Output>,
    ) -> Result<Self> {
        Ok(Self {
            manifest: recipe.manifest,
            shim: recipe.executable,
            rustdoc: selected_rustdoc_with(&mut lookup, run)?,
            cargo: selected_cargo(lookup),
        })
    }
}

impl DoctestSteps for CargoDoctests<'_> {
    fn command(&mut self, package_spec: &str, target_dir: &Path, capture: &Path) -> Result<Command> {
        doctest_command(
            self.manifest,
            package_spec,
            target_dir,
            self.shim,
            self.cargo.clone(),
            self.rustdoc.clone(),
            capture,
        )
    }

    fn plan(
        &mut self,
        mut command: Command,
        capture: &Path,
        packages: &crate::plan::Packages<'_>,
        package_id: &str,
    ) -> Result<(Job, crate::edges::Platforms)> {
        crate::plan::ordinary_doctest_job(&mut command, self.shim, capture, packages, package_id)
    }

    fn compile(&mut self, command: Command) -> Result<Vec<crate::plan::Artifact>> {
        compile_doctests(command)
    }

    fn bind(
        &mut self,
        job: &Job,
        record: Compilation,
        artifacts: &[crate::plan::Artifact],
        packages: &crate::plan::Packages<'_>,
        app: &Applicability<'_>,
    ) -> Result<Observation> {
        crate::plan::bind_doctest(job, record, artifacts, packages, app)
    }
}

pub(super) fn collect(
    recipe: &crate::plan::Recipe<'_>,
    workspace: &crate::Workspace,
    packages: &crate::plan::Packages<'_>,
    selected: &std::collections::BTreeSet<String>,
    app: &Applicability<'_>,
    pending: &std::collections::BTreeSet<usize>,
    lookup: impl FnMut(&str) -> Option<OsString>,
) -> Result<(Vec<Coverage>, std::collections::BTreeSet<usize>)> {
    let mut steps = CargoDoctests::new(recipe, lookup, |mut command| command.output())?;
    collect_with(workspace, packages, selected, app, pending, &mut steps)
}

/// Collects doctest evidence for the `selected` workspace packages whose doctests could
/// show a `pending` declaration used, and reports which declarations doctests always see.
fn collect_with(
    workspace: &crate::Workspace,
    packages: &crate::plan::Packages<'_>,
    selected: &std::collections::BTreeSet<String>,
    app: &Applicability<'_>,
    pending: &std::collections::BTreeSet<usize>,
    steps: &mut impl DoctestSteps,
) -> Result<(Vec<Coverage>, std::collections::BTreeSet<usize>)> {
    let mut coverage = Vec::new();
    let mut active = std::collections::BTreeSet::new();
    for (position, package) in packages.metadata.workspace_packages().into_iter().enumerate() {
        let package_id = &packages.ids[&package.id.repr];
        if !selected.contains(package_id) || !package.targets.iter().any(|target| target.doctest) {
            continue;
        }
        let owner = workspace
            .packages
            .iter()
            .find(|owner| owner.manifest_path == package.manifest_path.as_std_path())
            .ok_or_else(|| ohno::app_err!("missing doctest package selector"))?;
        let spec = owner.cargo_spec();
        // The position keeps directories distinct for package names that differ
        // only in case, which share a directory on case-insensitive filesystems.
        // #[gamma::skip(collection.reverse_array, reason = "str::replace with a char array replaces every char in the set, so the order of '[' and ']' cannot change the result", tag = "equivalent")]
        let directory = format!("{position}-{}", spec.replace(['[', ']'], "_"));
        let target = workspace.evidence_target_dir.path().join("doctests").join(directory);
        let capture = target.join("captures");
        std::fs::create_dir_all(&capture).into_app_err("cannot create doctest capture directory")?;
        let command = steps.command(&spec, &target, &capture)?;
        let (job, platforms) = steps
            .plan(command, &capture, packages, package_id)
            .into_app_err(format!("failed while planning doctests for {}", package.name))?;
        let app = Applicability {
            platforms: Some(&platforms),
            ..*app
        };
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
        let command = steps.command(&spec, &target, &capture)?;
        let artifacts = steps
            .compile(command)
            .into_app_err(format!("failed while collecting doctest evidence for {}", package.name))?;
        let completed = rustdoc_results(&capture).into_app_err(format!("doctest results for {}", package.name))?;
        let mut observed = Vec::new();
        // Because the enclosing rustdoc suite passed, a failed compiler process
        // here was expected by that test. The complete start/result join above
        // ensures a shim error cannot impersonate such a result.
        for record in completed.filter(|record| record.success) {
            observed.push(steps.bind(&job, record, &artifacts, packages, &app)?);
        }
        crate::plan::canonicalize_observations(&mut observed);
        coverage.push(Coverage { job, observed });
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

pub(crate) fn selected_cargo(lookup: impl FnOnce(&str) -> Option<OsString>) -> OsString {
    tool_or_default(lookup("CARGO"), "cargo")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod in_memory_tests;

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
