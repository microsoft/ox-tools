// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Shared fakes for the tests, unit and integration alike.
//!
//! Nearly every command is a function of a [`Host`], so nearly every test needs one. Defining a
//! capturing host once means the stream-plumbing is written and exercised in exactly one place
//! instead of being copied, subtly differently, into a dozen `mod tests` blocks.
//!
//! Reached from `tests/` through the `internals` feature. A `cfg(test)` gate would not do: `tests/`
//! compiles as its own crate and sees nothing such a gate creates, which would leave the
//! integration tests maintaining a second capturing host of their own.

#![cfg_attr(coverage_nightly, coverage(off))]
#![expect(
    clippy::must_use_candidate,
    reason = "dropping a fixture result makes incomplete test setup apparent through test behavior"
)]

use core::cell::{Cell, RefCell};
use core::fmt;
use core::panic::AssertUnwindSafe;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock, mpsc};
use std::{fs, panic, thread};

use camino::{Utf8Path, Utf8PathBuf};

use crate::HashMap;
use crate::commands::Host;
use crate::exec::Workspace;

mod project;

#[doc(inline)]
pub use project::{write_fixture, write_project};

pub fn clean_hints(hints: &crate::discover::Hints, root: &Utf8Path, policies: &[Vec<String>]) -> crate::Result<crate::discover::Hints> {
    hints.cleaned(root, policies).map(|(cleaned, _)| cleaned)
}

/// Removes repository-local Git variables from an owned fixture subprocess.
#[cfg(not(miri))]
pub fn clear_git_environment(command: &mut Command) {
    // Match `git rev-parse --local-env-vars` without starting another process.
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(name);
    }
}

/// Runs Git in the fixture, independent of repository-local environment inherited from a hook.
#[cfg(not(miri))]
pub fn git_fixture_command(root: &Utf8Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(root);
    clear_git_environment(&mut command);
    command
}

/// Commits `pathspec` in a new fixture repository without inherited hooks or signing.
///
/// Returns its HEAD and panics if native Git cannot complete fixture setup.
#[cfg(not(miri))]
pub fn commit_git_fixture(root: &Utf8Path, pathspec: &str) -> String {
    let git = |args: &[&str]| {
        let output = git_fixture_command(root)
            .args(args)
            .output()
            .expect("the native Git fixture requires git on PATH");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    git(&["init", "--quiet", "--template="]);
    // Override user hooks in this throwaway repository, including for linked worktrees.
    git(&["config", "--local", "core.hooksPath", ".git/fixture-hooks"]);
    // Fixture files are written with LF. Linked worktrees must also check them out unchanged.
    git(&["config", "--local", "core.autocrlf", "input"]);
    git(&["add", "--", pathspec]);
    git(&[
        "-c",
        "user.name=cargo-gamma test",
        "-c",
        "user.email=cargo-gamma@example.invalid",
        "commit",
        "--no-gpg-sign",
        "--quiet",
        "-m",
        "fixture",
        "-m",
        "Co-authored-by: Copilot App <223556219+Copilot@users.noreply.github.com>",
    ]);
    String::from_utf8(git(&["rev-parse", "HEAD"]))
        .expect("Git object names are ASCII")
        .trim()
        .to_owned()
}

type PauseChannels = (mpsc::SyncSender<usize>, mpsc::Receiver<()>);

/// One lazily initialized registry for a command boundary.
///
/// Each instance maps a workspace root to the reached/release channels for a one-shot pause.
/// Separate instances keep independently controlled command boundaries from consuming each
/// other's registrations.
type Pauses = OnceLock<Mutex<crate::HashMap<Utf8PathBuf, PauseChannels>>>;

static CACHE_ADOPTION_PAUSES: Pauses = OnceLock::new();
static WORKSPACE_PREPARATION_PAUSES: Pauses = OnceLock::new();

thread_local! {
    /// The cache home owned by the integration-test workspace on this thread.
    static CACHE_HOME: RefCell<Option<Utf8PathBuf>> = const { RefCell::new(None) };
    #[cfg(test)]
    static AMBIENT_CACHE_HOME: Cell<bool> = const { Cell::new(false) };
}

/// The environment variable inherited by nested Cargo Gamma processes in tests.
pub(crate) const CACHE_HOME_VAR: &str = "CARGO_GAMMA_TEST_CACHE_HOME";

/// Runs the command-line entry point with its default cache inside the selected test workspace.
///
/// Integration tests compile this library as a dependency, so `cfg(test)` does not reach its
/// production cache resolver. The unsupported `internals` feature exposes this wrapper instead:
/// it finds the same `--dir` the command will parse and establishes a thread-local cache home
/// before dispatch. No process-global environment is changed, so parallel tests remain sound.
pub fn run<H, A, S>(host: &mut H, args: A) -> i32
where
    H: Host,
    A: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let root = selected_root(&args);

    with_cache_home(&root, || crate::commands::run(host, args))
}

/// Returns the campaign-cache base an integration test gets for `root`.
pub fn gamma_base(root: &Utf8Path) -> Utf8PathBuf {
    with_cache_home(root, || crate::exec::campaign_base(root, &root.join("target"), None))
}

/// Returns where a normal production process would keep target-resident campaign state for `root`.
///
/// Tests use this only to prove that a fixture did not touch the user's platform cache.
pub fn production_gamma_base(root: &Utf8Path) -> Utf8PathBuf {
    crate::exec::production_campaign_base(root, &root.join("target"))
}

/// The active private cache home, when this process is executing test scaffolding.
pub(crate) fn cache_home(root: &Utf8Path) -> Option<Utf8PathBuf> {
    #[cfg(test)]
    if AMBIENT_CACHE_HOME.with(Cell::get) {
        return None;
    }
    let active = CACHE_HOME.with(|home| home.borrow().clone());

    active.or_else(|| cfg!(test).then(|| owned_cache_home(root)))
}

// Only isolated subprocess fixtures with explicitly owned environment cache paths use this scope.
#[cfg(all(test, not(miri)))]
#[cfg_attr(loom, expect(dead_code, reason = "loom excludes the native workspace subprocess fixtures"))]
pub(crate) fn with_ambient_cache_home<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            AMBIENT_CACHE_HOME.with(|active| active.set(self.0));
        }
    }

    let previous = AMBIENT_CACHE_HOME.with(|active| active.replace(true));
    let _restore = Restore(previous);
    operation()
}

/// Adds the private cache home to a child command without changing this process's environment.
pub(crate) fn inherit_cache_home(command: &mut Command, home: Option<&Utf8Path>) {
    if let Some(home) = home {
        let _ = command.env(CACHE_HOME_VAR, home.as_std_path());
    }
}

fn selected_root(args: &[OsString]) -> Utf8PathBuf {
    let command_args = &args[..args.iter().position(|argument| argument == "--").unwrap_or(args.len())];
    let split = command_args
        .windows(2)
        .find(|pair| pair[0] == "--dir" || pair[0] == "-d")
        .and_then(|pair| Utf8PathBuf::from_path_buf(pair[1].clone().into()).ok());

    split
        .or_else(|| {
            command_args.iter().find_map(|argument| {
                let argument = argument.to_str()?;
                let value = argument.strip_prefix("--dir=").or_else(|| argument.strip_prefix("-d="))?;

                Some(Utf8PathBuf::from(value))
            })
        })
        .unwrap_or_else(|| Utf8PathBuf::from("."))
}

pub(crate) fn with_cache_home<T>(root: &Utf8Path, operation: impl FnOnce() -> T) -> T {
    with_cache_home_at(owned_cache_home(root), operation)
}

/// Runs one test operation with an exact, already-owned private cache home.
pub(crate) fn with_cache_home_at<T>(home: Utf8PathBuf, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<Utf8PathBuf>);

    impl Drop for Restore {
        fn drop(&mut self) {
            CACHE_HOME.with(|home| {
                let _current = home.replace(self.0.take());
            });
        }
    }

    let previous = CACHE_HOME.with(|active| active.replace(Some(home)));
    let _restore = Restore(previous);

    operation()
}

fn owned_cache_home(root: &Utf8Path) -> Utf8PathBuf {
    // Keep nested runtime-library and linker paths below Windows' legacy path limit.
    crate::exec::absolute_test_path(root).join("target/g")
}

/// A deterministic pause at a registered command boundary.
#[derive(Debug)]
pub struct CommandPause {
    reached: mpsc::Receiver<usize>,
    release: Option<mpsc::SyncSender<()>>,
    waiting: bool,
}

impl CommandPause {
    /// Waits until the command reaches the registered boundary and returns the cache-lock identity
    /// carried into that boundary.
    pub fn wait(&mut self) -> usize {
        self.wait_timeout(Duration::from_mins(2))
            .expect("the command should reach its registered pause before the test budget expires")
    }

    pub(crate) fn wait_timeout(&mut self, timeout: Duration) -> Result<usize, mpsc::RecvTimeoutError> {
        let observation = self.reached.recv_timeout(timeout)?;
        self.waiting = true;

        Ok(observation)
    }

    /// Allows the paused command to continue.
    pub fn release(mut self) {
        self.release_waiter();
    }

    fn release_waiter(&mut self) {
        if self.waiting {
            let sender = self
                .release
                .take()
                .expect("a pause that reached the boundary retains exactly one release sender");
            let _released = sender.send(());
            self.waiting = false;
        }
    }
}

impl Drop for CommandPause {
    fn drop(&mut self) {
        self.release_waiter();
    }
}

fn hold_at(pauses: &'static Pauses, root: Utf8PathBuf) -> CommandPause {
    let (reached_sender, reached) = mpsc::sync_channel(0);
    let (release, release_receiver) = mpsc::sync_channel(0);
    let prior = pauses
        .get_or_init(|| Mutex::new(HashMap::default()))
        .lock()
        .expect("a prior command-pause test panicked while registering its pause")
        .insert(root, (reached_sender, release_receiver));

    assert!(prior.is_none(), "only one command pause may target a workspace boundary");

    CommandPause {
        reached,
        release: Some(release),
        waiting: false,
    }
}

/// Registers a pause after cache adoption and before execution starts.
pub fn hold_after_cache_adoption(root: Utf8PathBuf) -> CommandPause {
    hold_at(&CACHE_ADOPTION_PAUSES, root)
}

/// Registers a workspace-preparation pause for one workspace root.
pub fn hold_during_workspace_preparation(root: Utf8PathBuf) -> CommandPause {
    hold_at(&WORKSPACE_PREPARATION_PAUSES, root)
}

/// Registers an exclusive root-keyed, pre-released pause and returns any observation without waiting.
/// Registration is removed on return or unwind, even when preparation never reaches the pause.
#[cfg(any(test, feature = "internals"))]
pub(crate) fn observe_workspace_preparation<T>(root: &Utf8Path, operation: impl FnOnce() -> T) -> (T, Option<usize>) {
    struct Remove(Utf8PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _removed = WORKSPACE_PREPARATION_PAUSES
                .get()
                .expect("registering the observer initialized the registry")
                .lock()
                .expect("workspace-preparation callbacks do not run while the registry is locked")
                .remove(&self.0);
        }
    }
    let (reached, observed) = mpsc::sync_channel(1);
    let (release, released) = mpsc::sync_channel(1);
    release
        .send(())
        .expect("the new release channel has capacity and its receiver is alive");
    let previous = WORKSPACE_PREPARATION_PAUSES
        .get_or_init(|| Mutex::new(HashMap::default()))
        .lock()
        .expect("workspace-preparation callbacks do not run while the registry is locked")
        .insert(root.to_owned(), (reached, released));
    assert!(previous.is_none(), "a workspace cannot have two preparation observers");
    let _remove = Remove(root.to_owned());
    let output = operation();
    (output, observed.try_recv().ok())
}

fn pause_at(pauses: &Pauses, root: &Utf8Path, observation: usize) {
    let Some(pauses) = pauses.get() else {
        return;
    };
    let pause = pauses
        .lock()
        .expect("a prior command-pause test panicked while taking its pause")
        .remove(root);

    if let Some((reached, release)) = pause
        && reached.send(observation).is_ok()
    {
        let _released = release.recv();
    }
}

pub(crate) fn pause_after_cache_adoption(root: &Utf8Path, lock_identity: usize) {
    pause_at(&CACHE_ADOPTION_PAUSES, root, lock_identity);
}

pub(crate) fn pause_during_workspace_preparation(root: &Utf8Path, lock_identity: usize) {
    pause_at(&WORKSPACE_PREPARATION_PAUSES, root, lock_identity);
}

/// A [`Host`] that captures both streams in memory.
///
/// The defaults describe a plain redirected pipe: not a terminal, no width, and an empty
/// environment. [`Sink::terminal`] and [`Sink::with_env`] override those for the tests that care.
#[derive(Debug, Default)]
pub struct Sink {
    /// Everything written to the result stream.
    pub out: Vec<u8>,

    /// Everything written to the diagnostic stream.
    pub err: Vec<u8>,

    width: Option<u16>,
    env: Vec<(String, String)>,
}

impl Sink {
    /// Presents the host as a terminal of the given width.
    #[must_use]
    pub fn terminal(mut self, width: u16) -> Self {
        self.width = Some(width);
        self
    }

    /// Changes the width reported by this terminal.
    pub fn resize_terminal(&mut self, width: u16) {
        assert!(
            self.width.is_some(),
            "Sink::resize_terminal requires a Sink constructed with Sink::terminal"
        );
        self.width = Some(width);
    }

    /// Adds a variable to the fake environment.
    #[must_use]
    pub fn with_env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    /// The captured result stream, as text.
    #[must_use]
    pub fn out(&self) -> String {
        String::from_utf8(self.out.clone()).expect("output should be utf-8")
    }

    /// The captured diagnostic stream, as text.
    #[must_use]
    pub fn err(&self) -> String {
        String::from_utf8(self.err.clone()).expect("diagnostics should be utf-8")
    }
}

impl Host for Sink {
    fn output(&mut self) -> impl Write {
        &mut self.out
    }

    fn error(&mut self) -> impl Write {
        &mut self.err
    }

    fn is_terminal(&self) -> bool {
        self.width.is_some()
    }

    fn terminal_width(&self) -> Option<u16> {
        self.width
    }

    fn env(&self, name: &str) -> Option<String> {
        self.env.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
    }
}

/// A writer that refuses every write.
///
/// This stands in for the closed pipe you get when the user pipes the tool into `head`, which is
/// the only way the `?` on a `writeln!` to the console ever fires in practice.
#[derive(Debug)]
pub struct Broken;

impl Write for Broken {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }
}

/// A [`Host`] whose streams are both closed pipes.
#[derive(Debug)]
pub struct BrokenHost;
impl Host for BrokenHost {
    fn output(&mut self) -> impl Write {
        Broken
    }

    fn error(&mut self) -> impl Write {
        Broken
    }

    fn is_terminal(&self) -> bool {
        false
    }

    fn terminal_width(&self) -> Option<u16> {
        None
    }

    fn env(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Wraps a scratch directory as a workspace whose test binaries are `/bin/sh` running `body`.
///
/// The real spawn, drain, wait and kill machinery is exercised; only the compiled test harness is
/// stood in for. The script is passed as an argument rather than written to disk, because a file
/// made executable while other threads are forking can be refused with `ETXTBSY`, which would make
/// such tests fail intermittently for a reason unrelated to what they assert.
///
/// That argument is a *positional* one, and a real test binary reads its positional arguments as
/// test-name filters — so the tool drops them whenever it narrows a run to chosen tests, and the
/// shell would then be started with no script at all. A test that narrows the selection therefore
/// belongs on [`helper_workspace`], whose directives are `--`-prefixed and survive.
#[cfg(unix)]
pub fn shell_workspace(prefix: &str, body: &str) -> (tempfile::TempDir, Workspace) {
    let directory = workdir(prefix);
    let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the scratch path is UTF-8");
    let target = root.join("target");
    let mut work = Workspace::adopt(root, target);

    work.set_test_args(vec!["-c".to_owned(), body.to_owned()]);

    (directory, work)
}

/// The source of the stand-in test binary [`helper_workspace`] runs.
///
/// A compiled helper rather than a shell script because the verdict machinery has to be exercised
/// on every platform the tool builds for, and a fixture that only exists on Unix leaves the whole
/// of it unproven on Windows — which is how a build that does not compile there gets to land.
///
/// The helper reads its behaviour from its command line, one directive per argument, in order:
///
/// | Directive | Effect |
/// |---|---|
/// | `print:TEXT` | Writes `TEXT` and a newline to stdout, flushed |
/// | `sleep:MS` | Sleeps for `MS` milliseconds |
/// | `exit:CODE` | Stops there and exits with `CODE` |
/// | `require-file:PATH` | Exits 1 unless `PATH` names a file, relative to the working directory |
/// | `wait-file:PATH\|MS` | Waits up to `MS` milliseconds for `PATH` to name a file, then exits 1 if it does not |
/// | `write-env:FILE\|VAR\|VAR` | Writes the named variables' values, space separated, to `FILE` |
/// | `write-le:VAR\|N\|N` | Writes each `N` as a little-endian `u32` to the file the variable `VAR` names |
/// | `flood:BYTES` | Writes at least `BYTES` of filler to stdout |
/// | `when-env:VAR\|DIRECTIVE` | Runs `DIRECTIVE` only when `VAR` is set |
/// | `when-arg:ARG\|DIRECTIVE` | Runs `DIRECTIVE` only when `ARG` appears in command line arguments |
/// | `touch:PATH` | Creates an empty file at `PATH` |
/// | `spawn:DIRECTIVE\|DIRECTIVE` | Starts another copy of the helper on those directives and does not wait for it |
/// | `eat:MIB` | Holds `MIB` mebibytes of touched memory until the process ends |
///
/// Directives are written as `--gamma-step=DIRECTIVE`, and every other argument is ignored — which
/// is what lets a test pass harness arguments such as `--nocapture` through the same list, and what
/// lets the helper survive being handed the test-name filters a narrowed run selects. A real
/// libtest harness reads its bare arguments as those filters, so a fixture carrying its script in
/// one would be claiming that the semantics the tool has to compose with do not exist. A
/// `--gamma-step=` argument naming no known directive exits 97, so a typo in a fixture is loud
/// rather than silently passing.
const HELPER_SOURCE: &str = include_str!("../tests/support/gamma-helper.rs");

/// Environment variable supplying a prebuilt stand-in test helper executable.
///
/// When set, [`helper_binary_path`] validates that the value is an absolute UTF-8 path to an
/// existing file and skips on-demand compilation with `rustc`.
const TEST_HELPER_VAR: &str = "CARGO_GAMMA_TEST_HELPER";
const BUILT_HELPER: Option<&str> = option_env!("CARGO_GAMMA_BUILT_HELPER");

/// Bumped whenever [`HELPER_SOURCE`] changes, so a binary left behind by an older tree is replaced
/// rather than reused.
const HELPER_VERSION: u32 = 7;

/// Resolves the explicit override, same-host hint, or runtime fallback in that order.
///
/// A configured override must be an absolute UTF-8 path to an existing file; invalid or missing
/// overrides fail loudly rather than falling back to compilation or `PATH`.
#[cfg_attr(coverage_nightly, coverage(off))]
fn resolve_helper_binary_path(
    explicit: Option<OsString>,
    build_hint: Option<&str>,
    is_file: impl FnOnce(&Path) -> bool,
    build: impl FnOnce() -> Utf8PathBuf,
) -> Utf8PathBuf {
    if let Some(raw) = explicit {
        let path = Utf8PathBuf::from_path_buf(raw.into()).unwrap_or_else(|non_utf8| {
            panic!("{TEST_HELPER_VAR} must be a valid UTF-8 path: {}", non_utf8.display());
        });
        assert!(path.is_absolute(), "{TEST_HELPER_VAR} must be an absolute path: {path}");
        assert!(
            is_file(path.as_std_path()),
            "{TEST_HELPER_VAR} does not name an existing file: {path}"
        );
        return path;
    }

    if let Some(hint) = build_hint.map(Utf8Path::new)
        && hint.is_absolute()
        && is_file(hint.as_std_path())
    {
        return hint.to_owned();
    }

    build()
}

/// The stand-in test binary override, same-host Cargo build output, or runtime fallback.
///
/// Same-host Cargo builds copy the build-script executable under the helper's private name.
/// Only test scaffolding uses that path; if the executable is unavailable in the test
/// environment, the standalone source is compiled on first use instead.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn helper_binary_path() -> &'static camino::Utf8Path {
    static BUILT: OnceLock<Utf8PathBuf> = OnceLock::new();

    BUILT
        .get_or_init(|| {
            let explicit = std::env::var_os(TEST_HELPER_VAR);
            #[cfg(test)]
            let mut source = if explicit.is_some() { "override" } else { "build-script" };
            let path = resolve_helper_binary_path(explicit, BUILT_HELPER, Path::is_file, || {
                #[cfg(test)]
                {
                    source = "runtime-fallback";
                }
                build_helper_binary(&test_work())
            });
            #[cfg(test)]
            if std::env::var_os("CARGO_GAMMA_TRACE_TEST_HELPER").is_some() {
                eprintln!("gamma helper: {source} {path}");
            }
            path
        })
        .as_path()
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn build_helper_binary(work: &Utf8Path) -> Utf8PathBuf {
    fs::create_dir_all(work.as_std_path()).expect("the test work directory should be creatable");

    let suffix = std::env::consts::EXE_SUFFIX;
    let helper = work.join(format!("gamma-helper-{HELPER_VERSION}{suffix}"));

    if helper.exists() {
        return helper;
    }

    // Compiled to a name nothing else can be holding and then moved into place, because
    // another test process may be doing the same thing at the same moment and a half-written
    // executable is refused with `ETXTBSY` on Unix and a sharing violation on Windows.
    let staging = tempfile::Builder::new()
        .prefix("gamma-helper-build")
        .tempdir_in(work.as_std_path())
        .expect("the staging directory should be creatable");
    let source = staging.path().join("helper.rs");
    let staged = staging.path().join(format!("helper{suffix}"));

    fs::write(&source, HELPER_SOURCE).expect("the helper source should be writable");

    let built = Command::new("rustc")
        .arg("--edition")
        .arg("2024")
        .arg("-C")
        .arg("debuginfo=0")
        .arg("-o")
        .arg(&staged)
        .arg(&source)
        .output()
        .expect("rustc should be on the path of anything running these tests");

    assert!(
        built.status.success(),
        "the test helper should compile: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    // A rename that loses the race is not an error: whoever won wrote the same bytes from the
    // same source, and the loser's copy goes with the staging directory.
    let _moved = fs::rename(&staged, helper.as_std_path());

    assert!(helper.exists(), "the test helper should be in place at {helper}");

    helper
}

/// Wraps a scratch directory as a workspace whose test binary is the portable helper.
///
/// The real spawn, drain, wait and kill machinery is exercised on every platform; only the
/// compiled test harness is stood in for. See `HELPER_SOURCE` for the directives `script` is
/// written in.
pub fn helper_workspace(prefix: &str, script: &[&str]) -> (tempfile::TempDir, Workspace) {
    let directory = workdir(prefix);
    let root = Utf8PathBuf::from_path_buf(directory.path().to_path_buf()).expect("the scratch path is UTF-8");
    let target = root.join("target");
    let mut work = Workspace::adopt(root, target);

    // A step that is already a harness argument is passed through as written — a fixture uses those
    // to exercise the tool's reading of the user's own arguments, and wrapping one would hide it.
    work.set_test_args(
        script
            .iter()
            .map(|step| {
                if step.starts_with("--") {
                    (*step).to_owned()
                } else {
                    format!("--gamma-step={step}")
                }
            })
            .collect(),
    );

    (directory, work)
}

/// One `HELPER_SOURCE` directive, spelled the way the helper reads it from its command line.
pub fn directive(step: impl fmt::Display) -> String {
    format!("--gamma-step={step}")
}

/// A [`TestBinary`](crate::exec::TestBinary) naming the portable helper.
pub fn helper() -> crate::exec::TestBinary {
    test_binary(helper_binary_path().as_str())
}

/// A [`TestBinary`](crate::exec::TestBinary) at `path`, with everything else left at its default.
///
/// Most tests care about one field — where the executable is, or which package it belongs to — and
/// spelling out the rest at each site makes adding a field a sweep through the whole suite.
pub fn test_binary(path: &str) -> crate::exec::TestBinary {
    crate::exec::TestBinary {
        path: Utf8PathBuf::from(path),
        functions: None,
        package: String::new(),
        package_id: String::new(),
        target: String::new(),
        target_kind: String::new(),
        manifest_dir: Utf8PathBuf::new(),
        linked_sources: None,
        libtest: Some(true),
        baseline: Duration::ZERO,
        budget: None,
        tests: None,
        peak: None,
        memory: None,
    }
}

/// Records every event a run publishes, so a test can assert on what it announced.
///
/// The console implementations format and discard; this keeps the structure, which is what an
/// assertion about "did this phase run" actually needs.
#[derive(Debug, Default)]
pub struct Recorder {
    /// Every `(verb, detail)` pair, in the order it was published.
    pub phases: Vec<(String, String)>,

    /// How many mutants were announced.
    pub mutants: usize,

    /// Number of workload entries and worker lanes announced for the sweep.
    pub sweep_plan: Option<(usize, usize)>,

    /// Number of mutant-start events announced by workers.
    pub mutant_starts: usize,

    /// Number of quiet-sweep heartbeat events.
    pub heartbeats: usize,

    /// Every warning the run raised, in order.
    pub warnings: Vec<String>,

    /// Every compiler-unviability census update, in publication order.
    pub convergence: Vec<usize>,
}

impl crate::exec::Events for Recorder {
    fn phase(&mut self, verb: &str, detail: &str) {
        self.phases.push((verb.to_owned(), detail.to_owned()));
    }

    fn warn(&mut self, message: &str) {
        self.warnings.push(message.to_owned());
    }

    fn mutant(&mut self, _mutant: &crate::model::Mutant) {
        self.mutants = self.mutants.saturating_add(1);
    }

    fn sweep_planned(&mut self, work: &[crate::estimate::MutationWork], jobs: usize) {
        self.sweep_plan = Some((work.len(), jobs));
    }

    fn mutant_started(&mut self) {
        self.mutant_starts = self.mutant_starts.saturating_add(1);
    }

    fn heartbeat(&mut self) {
        self.heartbeats = self.heartbeats.saturating_add(1);
    }

    fn convergence_progress(&mut self, unviable: usize) {
        self.convergence.push(unviable);
    }
}

/// Shares a scratch directory with other test binaries built in the same target tree.
fn test_work() -> Utf8PathBuf {
    let exe = std::env::current_exe().expect("the running test binary has an executable path");
    test_work_for(Utf8Path::from_path(&exe).expect("the target path is UTF-8"))
}

fn test_work_for(exe: &Utf8Path) -> Utf8PathBuf {
    let directory = exe.parent().expect("the running executable has a containing directory");
    // Both `<profile>/deps` and `<profile>/build/<crate>/<hash>/out` contain test binaries.
    let artifacts = if directory.ends_with("out") {
        directory.ancestors().nth(3).filter(|dir| dir.ends_with("build"))
    } else {
        Some(directory).filter(|dir| dir.ends_with("deps"))
    };
    let target = artifacts.and_then(|dir| dir.ancestors().nth(2)).map_or(directory, |target| {
        // Keep target triples and tool-specific cache keys out of nested linker paths.
        target.ancestors().find(|dir| dir.ends_with("target")).unwrap_or(target)
    });
    target.join("test-work")
}

/// Creates a temporary directory under Cargo's target directory.
///
/// Tests that shell out to cargo need their scratch space on the same file system as the target
/// directory, and keeping it there also means `cargo clean` sweeps up anything a panicking test
/// leaked.
#[must_use]
pub fn workdir(prefix: &str) -> tempfile::TempDir {
    let work = test_work();

    fs::create_dir_all(&work).expect("the test work directory should be creatable");
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(work)
        .expect("the temporary directory should be creatable")
}

/// Creates a private temporary directory outside the repository checkout.
///
/// Redirected-cache fixtures must not inherit permissions from the checkout: containerized build
/// agents may mount it under a non-sticky shared directory, which is exactly an unsafe cache
/// ancestry the production check must reject.
#[must_use]
pub fn private_system_tempdir(prefix: &str) -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();

    builder.prefix(prefix);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        builder.permissions(fs::Permissions::from_mode(0o700));
    }

    builder
        .tempdir()
        .expect("the redirected-cache fixture should be creatable in the system temporary directory")
}

/// Announces that a test is standing down, and says why.
///
/// A test that returns early because the host cannot support it is indistinguishable, in the run
/// output, from one that ran and passed — and the tests that do this are the ones asserting that a
/// runaway mutant is stopped, which is not a contract anybody should be able to believe is checked
/// when it is not. Whoever reads a green run is owed the list of what was not asked.
///
/// Written straight to the standard error stream rather than through `eprintln!`, because libtest
/// captures the macros and replays them only for tests that *fail* — so a passing test has no other
/// way to put a line in the output. Under `--nocapture` both would work; the point is the ordinary
/// run.
///
/// Returns `true`, so a caller can write `if unsupported(…) { return; }` and read it as a sentence.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn standing_down(what: &str, why: &str) -> bool {
    let count = STOOD_DOWN.fetch_add(1, Ordering::Relaxed) + 1;
    let line = format!("standing down ({count}): {what} — {why}\n");
    let _written = io::stderr().write_all(line.as_bytes());

    true
}

/// How many tests have stood down in this process, so the lines can be counted and told apart.
static STOOD_DOWN: AtomicUsize = AtomicUsize::new(0);

/// Reports whether the host can bound a subtree's memory, standing down loudly when it cannot.
///
/// The one place the check is written, so that the reason a test skipped is the reason the tool
/// itself would give a user.
#[must_use]
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn without_memory_support(what: &str) -> bool {
    match crate::exec::memory_support() {
        Ok(()) => false,
        Err(reason) => standing_down(what, &reason.to_string()),
    }
}

/// How long [`within`] waits before calling a closure hung.
///
/// Deliberately far longer than any correct closure needs. The failure this guards against is a
/// deadlock, which does not finish in *any* budget, so the only thing a tight budget could buy is
/// a false failure on a machine that was merely busy — and a watchdog that cries wolf is one
/// somebody eventually deletes. A minute is nothing against a suite that would otherwise hang
/// until a human noticed.
pub const WATCHDOG: Duration = Duration::from_mins(1);

/// Runs `body` on its own thread and fails the test if it has not finished within `budget`.
///
/// Nothing else in the workspace can turn a hang into a failure: a deadlocked test does not go red,
/// it stops the run and holds the machine. `#[test]` has no timeout, `join` has no deadline, and
/// the two places that already needed one each hand-rolled a thread, a channel and a diagnostic —
/// which is three chances to get the budget wrong and one to get the join wrong, the latter wedging
/// the suite the test was written to protect.
///
/// The hung thread is deliberately **not** joined and not killed. There is no way to kill a thread
/// in Rust, and joining one that is stuck is exactly the wedge being escaped; the process is about
/// to fail and exit, and the operating system reclaims the thread. Leaving it running is the whole
/// point.
///
/// `body` must own everything it touches, because it outlives this call whenever it hangs — which
/// is the case that matters and the reason the bound is `'static` rather than scoped.
///
/// ```
/// use cargo_gamma_lib::testing::{WATCHDOG, within};
///
/// let doubled = within(WATCHDOG, "doubling", || 21 * 2);
///
/// assert_eq!(doubled, 42);
/// ```
///
/// # Panics
///
/// If `body` does not finish within `budget`, or panics. A panic inside `body` is re-raised here so
/// that it fails the test rather than being swallowed by the worker thread.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn within<T: Send + 'static>(budget: Duration, what: &str, body: impl FnOnce() -> T + Send + 'static) -> T {
    if std::env::var_os(crate::exec::UNDER_GAMMA_VAR).is_some() {
        return body();
    }

    let (sender, receiver) = mpsc::channel();

    // Detached on purpose: see above. The handle is dropped rather than joined.
    let _worker = thread::spawn(move || {
        // Caught rather than allowed to propagate, so that a panicking `body` arrives here as a
        // panic on the test's own thread instead of as a disconnected channel, which would be
        // reported as a hang and send the reader looking for a deadlock that is not there.
        let outcome = panic::catch_unwind(AssertUnwindSafe(body));

        let _delivered = sender.send(outcome);
    });

    match receiver.recv_timeout(budget) {
        Ok(Ok(value)) => value,
        Ok(Err(panic)) => panic::resume_unwind(panic),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what} did not finish within {budget:?}; it is hung")
        }

        // The worker sends before it can be dropped, so a disconnect means it vanished without
        // sending — which `catch_unwind` makes impossible for anything but an abort.
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("{what} ended without an answer")
        }
    }
}

/// A writer that accepts a fixed number of lines and then behaves like a closed pipe.
///
/// Lines rather than writes, because `writeln!` turns one call into several `write` calls and a
/// test that counted those would be asserting on the internals of `format_args!`.
#[derive(Debug)]
pub struct Flaky<'a> {
    remaining: &'a Cell<usize>,
}

impl Write for Flaky<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.remaining.get() == 0 {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }

        #[expect(clippy::naive_bytecount, reason = "a test double is not worth a dependency")]
        let lines = buf.iter().filter(|byte| **byte == b'\n').count();

        self.remaining.set(self.remaining.get().saturating_sub(lines));

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A [`Host`] whose streams close after a given number of lines.
///
/// Console output is written a line at a time, and a host that fails on the very first one only
/// ever proves the first `?` works. Moving the failure along one line at a time is what reaches
/// the rest of them.
#[derive(Debug)]
pub struct FlakyHost {
    remaining: Cell<usize>,
}

impl FlakyHost {
    /// Creates a host that accepts `lines` lines on each stream before failing.
    #[must_use]
    pub const fn new(lines: usize) -> Self {
        Self {
            remaining: Cell::new(lines),
        }
    }
}

impl Host for FlakyHost {
    fn output(&mut self) -> impl Write {
        Flaky {
            remaining: &self.remaining,
        }
    }

    fn error(&mut self) -> impl Write {
        Flaky {
            remaining: &self.remaining,
        }
    }

    fn is_terminal(&self) -> bool {
        false
    }

    fn terminal_width(&self) -> Option<u16> {
        None
    }

    fn env(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Asserts that `run` reports a closed pipe however many lines it managed to write first.
///
/// Every console line is a place the pipe can go away, and a `?` that is never taken is a `?` that
/// has never been shown to propagate rather than swallow.
pub fn fails_at_every_line<E: fmt::Display>(lines: usize, run: impl Fn(&mut FlakyHost) -> Result<(), E>) {
    for limit in 0..lines {
        let mut host = FlakyHost::new(limit);

        let error = run(&mut host).err().unwrap_or_else(|| panic!("line {limit} should have failed"));

        assert!(error.to_string().contains("broken pipe"), "line {limit}: {error}");
    }
}

#[cfg(all(test, not(miri)))]
#[path = "../tests/support/helper_target.rs"]
mod helper_target;

#[cfg(test)]
mod resolver_tests {
    use super::*;

    fn absolute_helper() -> &'static str {
        if cfg!(windows) {
            r"C:\target\gamma-helper.exe"
        } else {
            "/target/gamma-helper"
        }
    }

    #[test]
    fn prebuilt_helper_skips_compilation() {
        let helper = absolute_helper();
        let resolved = resolve_helper_binary_path(
            Some(OsString::from(helper)),
            Some(if cfg!(windows) { r"C:\other\helper.exe" } else { "/other/helper" }),
            |path| path == Path::new(helper),
            || panic!("a prebuilt helper must skip compilation"),
        );

        assert_eq!(resolved, Utf8Path::new(helper));
    }

    #[test]
    #[should_panic(expected = "must be an absolute path")]
    fn relative_prebuilt_helper_is_rejected() {
        _ = resolve_helper_binary_path(
            Some(OsString::from("gamma-helper")),
            Some(absolute_helper()),
            |_path| true,
            || panic!("a configured helper must skip compilation"),
        );
    }

    #[test]
    #[should_panic(expected = "does not name an existing file")]
    fn missing_prebuilt_helper_is_rejected() {
        let helper = if cfg!(windows) {
            r"C:\target\missing-helper.exe"
        } else {
            "/target/missing-helper"
        };

        _ = resolve_helper_binary_path(
            Some(OsString::from(helper)),
            Some(absolute_helper()),
            |path| path == Path::new(absolute_helper()),
            || panic!("a configured helper must skip compilation"),
        );
    }

    #[test]
    fn same_host_hint_skips_the_runtime_fallback() {
        let helper = absolute_helper();
        let resolved = resolve_helper_binary_path(
            None,
            Some(helper),
            |path| path == Path::new(helper),
            || panic!("a usable build hint must skip the runtime fallback"),
        );
        assert_eq!(resolved, Utf8Path::new(helper));
    }

    #[test]
    fn unavailable_build_hint_uses_the_runtime_fallback() {
        let resolved = resolve_helper_binary_path(
            None,
            Some(absolute_helper()),
            |path| {
                assert_eq!(path, Path::new(absolute_helper()));
                false
            },
            || Utf8PathBuf::from("runtime-helper"),
        );
        assert_eq!(resolved, Utf8Path::new("runtime-helper"));
    }

    #[test]
    fn absent_build_hint_uses_the_runtime_fallback_without_probing() {
        let resolved = resolve_helper_binary_path(
            None,
            None,
            |path| panic!("must not probe a host executable: {}", path.display()),
            || Utf8PathBuf::from("runtime-helper"),
        );
        assert_eq!(resolved, Utf8Path::new("runtime-helper"));
    }

    #[test]
    #[cfg(not(miri))]
    fn cross_target_build_excludes_a_potential_host_helper() {
        use std::ffi::OsStr;

        let out = Path::new("synthetic-out");
        let host = OsStr::new("aarch64-pc-windows-msvc");
        let target = OsStr::new("x86_64-pc-windows-msvc");

        let cross = helper_target::helper_output_dir(host, target, out);
        assert!(cross.is_none(), "must not bind a host executable for a different target");
        let resolved = resolve_helper_binary_path(
            None,
            cross.and_then(Path::to_str),
            |path| panic!("must not probe a host executable: {}", path.display()),
            || Utf8PathBuf::from("runtime-helper"),
        );
        assert_eq!(resolved, Utf8Path::new("runtime-helper"));
    }
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    use super::*;

    fn parity_helper_path(hint: Option<&str>, is_file: impl FnOnce(&Utf8Path) -> bool) -> Option<&Utf8Path> {
        let path = Utf8Path::new(hint?);
        assert!(is_file(path), "configured build helper is not a file: {path}");
        Some(path)
    }

    #[test]
    fn parity_helper_path_skips_an_absent_hint_without_probing() {
        assert!(parity_helper_path(None, |_| panic!("an absent hint must not be probed")).is_none());
    }

    #[test]
    #[should_panic(expected = "configured build helper is not a file: synthetic-missing-helper")]
    fn parity_helper_path_rejects_a_configured_non_file() {
        _ = parity_helper_path(Some("synthetic-missing-helper"), |_| false);
    }

    #[test]
    fn parity_helper_path_keeps_the_configured_file() {
        let hint = "synthetic-present-helper";
        assert_eq!(
            parity_helper_path(Some(hint), |path| path == Utf8Path::new(hint)),
            Some(Utf8Path::new(hint))
        );
    }

    #[test]
    #[cfg(feature = "system-tests")]
    fn build_bound_helper_matches_the_runtime_fallback_as_a_direct_executable() {
        let Some(bound) = parity_helper_path(BUILT_HELPER, Utf8Path::is_file) else {
            eprintln!("no same-host build helper is available for direct invocation parity");
            return;
        };
        if std::env::var_os(TEST_HELPER_VAR).is_none() {
            assert_eq!(helper_binary_path(), bound);
        }

        let directory = workdir("gamma-helper-parity-");
        let work = Utf8Path::from_path(directory.path()).expect("the fixture work directory is UTF-8");
        let fallback = resolve_helper_binary_path(None, Some(bound.as_str()), |_| false, || build_helper_binary(work));
        assert_ne!(bound, fallback.as_path());

        let invoke = |binary: &Utf8Path, args: &[&str]| {
            Command::new(binary)
                .current_dir(work)
                .args(args)
                .output()
                .expect("run the helper by path")
        };
        for (args, code, stdout) in [
            (&[][..], 0, ""),
            (&["--nocapture"][..], 0, ""),
            (&["--gamma-step=unknown"][..], 97, ""),
            (&["--gamma-step=print:known", "--gamma-step=exit:23"][..], 23, "known\n"),
            (
                &["--nocapture", "--gamma-step=when-arg:--nocapture|print:matched"][..],
                0,
                "matched\n",
            ),
        ] {
            let actual = invoke(bound, args);
            let reference = invoke(&fallback, args);
            assert_eq!(actual.status.code(), Some(code), "{args:?}");
            assert_eq!(actual.status, reference.status, "{args:?}");
            assert_eq!(actual.stdout, stdout.as_bytes(), "{args:?}");
            assert_eq!(actual.stdout, reference.stdout, "{args:?}");
            assert!(actual.stderr.is_empty(), "{args:?}: {:?}", actual.stderr);
            assert_eq!(actual.stderr, reference.stderr, "{args:?}");
        }

        for binary in [bound, fallback.as_path()] {
            let output = invoke(
                binary,
                &["--gamma-step=spawn:print:recursive|touch:done", "--gamma-step=wait-file:done|5000"],
            );
            assert_eq!(output.status.code(), Some(0), "{binary}");
            assert!(output.stderr.is_empty(), "{binary}: {:?}", output.stderr);
            let stdout = String::from_utf8(output.stdout).expect("helper prints UTF-8");
            let mut lines: Vec<_> = stdout.lines().collect();
            lines.sort_unstable();
            let ["recursive", spawned] = lines.as_slice() else {
                panic!("{binary} produced unexpected recursive output: {stdout:?}");
            };
            assert!(
                spawned
                    .strip_prefix("spawned ")
                    .and_then(|pid| pid.parse::<u32>().ok())
                    .is_some_and(|pid| pid > 0)
            );
            fs::remove_file(work.join("done")).expect("the recursive helper acknowledged completion");
        }
    }

    #[test]
    #[cfg(feature = "system-tests")]
    fn older_build_bound_helper_runs_during_a_new_publication() {
        use std::process::Stdio;
        use std::time::Instant;

        let Some(bound) = parity_helper_path(BUILT_HELPER, Utf8Path::is_file) else {
            eprintln!("no same-host build helper is available for the paused-copy regression");
            return;
        };
        let directory = workdir("gamma-paused-copy-");
        let out = directory.path();
        let invoke = |binary: &Path, print: &str, expected: &[u8]| {
            let mut child = Command::new(binary)
                .current_dir(out)
                .args([print, "--gamma-step=exit:23"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("launch the published helper by path");
            let deadline = Instant::now() + Duration::from_secs(5);
            let output = loop {
                match child.try_wait() {
                    Ok(Some(_)) => break child.wait_with_output().expect("collect the helper output"),
                    Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                    result => {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("helper {} did not exit within the deadline: {result:?}", binary.display());
                    }
                }
            };
            assert_eq!(output.status.code(), Some(23), "{}", binary.display());
            assert_eq!(output.stdout, expected, "{}", binary.display());
            assert!(output.stderr.is_empty(), "{}: {:?}", binary.display(), output.stderr);
        };

        let mut first = Vec::new();
        helper_target::publish_bound_helper(
            bound.as_std_path(),
            out,
            |path| fs::create_dir(path),
            |from, to| fs::copy(from, to),
            |line| first.push(line),
        );
        let old = helper_target::published_helper_path(&first);
        let original = fs::read(old).expect("snapshot the first published image");
        let second = RefCell::new(Vec::new());
        helper_target::publish_bound_helper(
            bound.as_std_path(),
            out,
            |path| fs::create_dir(path),
            |from, to| {
                fs::write(to, b"incomplete")?;
                assert!(second.borrow().is_empty(), "the second copy is not complete");
                assert_eq!(fs::read(old)?, original);
                invoke(old, "--gamma-step=print:old", b"old\n");
                fs::copy(from, to)
            },
            |line| second.borrow_mut().push(line),
        );

        let second = second.into_inner();
        let new = helper_target::published_helper_path(&second);
        assert_ne!(old, new);
        assert_eq!(fs::read(new).expect("read the completed second image"), original);
        invoke(old, "--gamma-step=print:old", b"old\n");
        invoke(new, "--gamma-step=print:new", b"new\n");
        eprintln!("launched the old helper during the paused copy and both helpers after publication");
    }

    #[test]
    #[cfg(windows)]
    fn fixture_owned_caches_leave_room_for_nested_runtime_artifacts() {
        let checkout = Utf8Path::new(r"D:\copilot\copilot-worktrees\ox-tools-gh\long-descriptive-worktree-for-gamma-tests");
        for (prefix, binary) in [
            ("run-contradicted-", "target/debug/deps/test.exe"),
            (
                "run-in-diff-mnemonic-",
                "target/aarch64-pc-windows-msvc/debug/build/cargo-gamma-lib/779e7cd6219f7a8a/out/test.exe",
            ),
            (
                "run-contradicted-",
                concat!(
                    "target/anvil/careful/",
                    "def957107bdfd09bad157459b04b48fd1775e2e28c23e10ff7cc536eccd39cfb",
                    "/debug/deps/test.exe",
                ),
            ),
        ] {
            let root = test_work_for(&checkout.join(binary)).join(format!("{prefix}abcdef"));
            let home = owned_cache_home(&root);
            let runtime =
                gamma_base(&root).join("target/debug/build/cargo-gamma-rt/0123456789abcdef/out/libgamma_rt-0123456789abcdef.rlib");

            assert!(home.starts_with(&root), "the fixture must own its cache: {home}");
            assert!(runtime.starts_with(&home), "the runtime must stay in the fixture cache: {runtime}");
            assert!(
                runtime.as_str().encode_utf16().count() < 260,
                "nested runtime paths must fit legacy Windows linkers: {runtime}"
            );
            assert_ne!(home, owned_cache_home(&root.with_file_name("another-fixture")));
        }
    }

    /// The watchdog returns what the closure returned, and does it on the closure's own thread.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_closure_that_finishes_gets_its_value_back() {
        if std::env::var_os(crate::exec::UNDER_GAMMA_VAR).is_some() {
            return;
        }

        let id = within(WATCHDOG, "reporting a thread id", || thread::current().id());

        assert_eq!(within(WATCHDOG, "adding", || 21 + 21), 42);
        assert_ne!(id, thread::current().id(), "the body must not run on the caller's thread");
    }

    /// A body that hangs fails the test rather than wedging the run.
    ///
    /// This is the whole point of the helper, so it is asserted directly: a body that never
    /// finishes has to come back as a panic on the caller's thread, and the panic has to name what
    /// hung, because a suite that stops without saying which test stopped it is a suite somebody
    /// debugs by bisection. A short budget is used here — the only place one is appropriate, since
    /// this body is *meant* to be late — and the hung thread is left running, which is exactly what
    /// the helper promises to do.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_body_that_never_finishes_is_reported_as_hung() {
        if std::env::var_os(crate::exec::UNDER_GAMMA_VAR).is_some() {
            return;
        }

        let (release, released) = mpsc::channel::<()>();
        let hung = panic::catch_unwind(|| {
            within(Duration::from_millis(50), "a deliberately hung body", move || {
                // Blocks until the sender is dropped, which happens when this test returns. The
                // wait is a real block rather than a sleep so that the body is genuinely still
                // running when the watchdog gives up on it, which a sleep could not guarantee.
                let _woken = released.recv();
            });
        })
        .expect_err("a hung body must fail the test");

        let message = hung
            .downcast_ref::<String>()
            .map_or_else(|| "not a string".to_owned(), Clone::clone);

        assert!(message.contains("a deliberately hung body"), "{message}");
        assert!(message.contains("is hung"), "{message}");

        drop(release);
    }

    /// A panic inside the body reaches the caller as that same panic.
    ///
    /// Otherwise a watchdog would convert every assertion failure inside it into "it is hung",
    /// which is the wrong diagnosis and sends the reader hunting for a deadlock that is not there.
    #[test]
    fn a_body_that_panics_fails_with_its_own_message_rather_than_as_a_hang() {
        let raised = panic::catch_unwind(|| {
            within(WATCHDOG, "a body that fails", || panic!("the assertion the body made"));
        })
        .expect_err("a panicking body must fail the test");

        let message = raised
            .downcast_ref::<&str>()
            .map_or_else(|| "not a string".to_owned(), |text| (*text).to_owned());

        assert_eq!(message, "the assertion the body made");
    }

    /// A default sink looks like a redirected pipe and captures both streams.
    #[test]
    fn a_default_sink_captures_both_streams_and_reports_no_terminal() {
        let mut sink = Sink::default();

        write!(sink.output(), "result").expect("write");
        write!(sink.error(), "progress").expect("write");

        assert_eq!(sink.out(), "result");
        assert_eq!(sink.err(), "progress");
        assert!(!sink.is_terminal());
        assert_eq!(sink.terminal_width(), None);
        assert_eq!(sink.env("GAMMA_NOT_SET"), None);
    }

    /// The builders override the terminal and environment answers.
    #[test]
    fn the_builders_override_the_terminal_and_the_environment() {
        let sink = Sink::default().terminal(80).with_env("CI", "true");

        assert!(sink.is_terminal());
        assert_eq!(sink.terminal_width(), Some(80));
        assert_eq!(sink.env("CI").as_deref(), Some("true"));
        assert_eq!(sink.env("OTHER"), None);
    }

    #[test]
    #[should_panic(expected = "Sink::resize_terminal requires a Sink constructed with Sink::terminal")]
    fn a_redirected_sink_cannot_be_resized_into_a_mixed_terminal_state() {
        Sink::default().resize_terminal(80);
    }

    #[test]
    fn integration_dispatch_finds_every_supported_directory_spelling_and_defaults_safely() {
        let split = [OsString::from("cargo-gamma"), OsString::from("--dir"), OsString::from("split")];
        let long_joined = [OsString::from("cargo-gamma"), OsString::from("--dir=long")];
        let short_joined = [OsString::from("cargo-gamma"), OsString::from("-d=short")];
        let forwarded_split = [
            OsString::from("cargo-gamma"),
            OsString::from("--"),
            OsString::from("--dir"),
            OsString::from("forwarded"),
        ];
        let forwarded_joined = [
            OsString::from("cargo-gamma"),
            OsString::from("--"),
            OsString::from("--dir=forwarded"),
        ];

        assert_eq!(selected_root(&split), "split");
        assert_eq!(selected_root(&long_joined), "long");
        assert_eq!(selected_root(&short_joined), "short");
        assert_eq!(selected_root(&forwarded_split), ".");
        assert_eq!(selected_root(&forwarded_joined), ".");
        assert_eq!(selected_root(&[OsString::from("cargo-gamma")]), ".");
    }

    /// Every stream of a broken host fails, on both write and flush.
    #[test]
    fn a_broken_host_fails_every_write_and_every_flush() {
        let mut host = BrokenHost;

        assert_eq!(host.output().write(b"x").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(host.output().flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(host.error().write(b"x").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(host.error().flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(!host.is_terminal());
        assert_eq!(host.terminal_width(), None);
        assert_eq!(host.env("PATH"), None);
    }

    /// The flaky host lets exactly the budgeted number of lines through.
    #[test]
    fn a_flaky_host_fails_once_its_line_budget_is_spent() {
        let mut host = FlakyHost::new(2);

        writeln!(host.error(), "first").expect("first line");
        writeln!(host.error(), "second").expect("second line");

        assert_eq!(writeln!(host.output(), "third").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        host.error().flush().expect("flushing a live stream should succeed");
        assert!(!host.is_terminal());
        assert_eq!(host.terminal_width(), None);
        assert_eq!(host.env("PATH"), None);
    }

    /// The sweep helper walks the failure across every line it is told about.
    #[test]
    fn the_sweep_helper_moves_the_failure_along_one_line_at_a_time() {
        fails_at_every_line(3, |host| {
            let mut stream = host.error();

            writeln!(stream, "one")?;
            writeln!(stream, "two")?;
            writeln!(stream, "three")
        });
    }

    /// The work directory lands under the workspace target directory so `cargo clean` sweeps it.
    #[test]
    fn a_work_directory_is_created_under_the_target_directory() {
        let dir = workdir("testing-workdir-");

        assert!(dir.path().is_dir());
        assert!(dir.path().to_string_lossy().contains("test-work"));
    }

    /// The portable helper compiles, runs, and does what its directives say — on every platform.
    ///
    /// Everything the verdict tests assert rests on this fixture behaving the way they describe,
    /// so it is proven directly rather than only through them: a helper that silently ignored a
    /// directive would turn tests about verdicts into tests that pass for the wrong reason.
    #[test]
    fn the_portable_helper_obeys_its_directives() {
        let script = [
            "--nocapture",
            "print:test a::b ... ok",
            "write-env:seen.txt|GAMMA_HELPER_UNSET",
            "when-env:PATH|print:seen the path",
            "when-env:GAMMA_HELPER_UNSET|exit:97",
            "exit:3",
        ];
        let (directory, _work) = helper_workspace("helper-self-", &script);

        let output = Command::new(helper().path.as_std_path())
            .args(script.iter().map(|step| {
                if step.starts_with("--") {
                    (*step).to_owned()
                } else {
                    directive(step)
                }
            }))
            .current_dir(directory.path())
            .output()
            .expect("the helper runs");

        assert_eq!(output.status.code(), Some(3));

        let text = String::from_utf8_lossy(&output.stdout);

        assert!(text.contains("test a::b ... ok"), "{text}");
        assert!(text.contains("seen the path"), "{text}");
        assert_eq!(
            fs::read_to_string(directory.path().join("seen.txt")).expect("the helper wrote the file"),
            ""
        );
    }

    /// A directive nobody implemented is loud, so a typo in a fixture cannot quietly pass.
    #[test]
    fn the_portable_helper_refuses_a_directive_it_does_not_know() {
        let status = Command::new(helper().path.as_std_path())
            .arg(directive("dance:jig"))
            .status()
            .expect("the helper runs");

        assert_eq!(status.code(), Some(97));
    }
}

/// Fixtures for the CI renderings, which all need a mutant with a known file, line and outcome.
pub mod ci_fixture {
    use camino::Utf8PathBuf;

    use crate::model::{Mutant, Outcome};
    use crate::ops::collect::Shape;

    pub fn mutant(file: &str, line: usize, mutator: &str, outcome: Outcome) -> Mutant {
        Mutant {
            id: format!("{file}:{line}:{mutator}").into(),
            ordinal: 0,
            file: (Utf8PathBuf::from(file)).into(),
            package: ("subject".to_owned()).into(),
            span: 0..1,
            line,
            end_line: line,
            column: 5,
            mutator: (mutator.to_owned()).into(),
            item_path: ("subject::f".to_owned()).into(),
            occurrence: 0,
            replacement_index: 0,
            original: "a > b".into(),
            replacement: "a >= b".into(),
            shape: Shape::Expr,
            confidence: cargo_gamma_engine::ops::collect::Confidence::Proven,
            outcome,
            suppression: None,
            expectation: None,
            test_timeout_multiplier: None,
            elapsed_ms: 0,
            killed_by: None,
            killer: None,
            note: None,
        }
    }

    pub fn root() -> Utf8PathBuf {
        Utf8PathBuf::from("/w")
    }
}

/// Fixtures for the diagnosis tests.
pub mod advise_fixture {
    use core::time::Duration;

    use camino::Utf8PathBuf;

    use crate::advise::{Finding, Timing};
    use crate::exec::TestBinary;
    use crate::model::{Mutant, Outcome};
    use crate::ops::collect::Shape;

    pub fn mutant(file: &str, mutator: &str, outcome: Outcome, ms: u64) -> Mutant {
        Mutant {
            id: format!("{file}{mutator}{ms}").into(),
            ordinal: 1,
            package: ("p".to_owned()).into(),
            mutator: (mutator.to_owned()).into(),
            file: (Utf8PathBuf::from(file)).into(),
            line: 1,
            end_line: 1,
            column: 1,
            span: 0..1,
            item_path: ("f".to_owned()).into(),
            occurrence: 0,
            replacement_index: 0,
            original: "a".into(),
            replacement: "b".into(),
            shape: Shape::Expr,
            confidence: cargo_gamma_engine::ops::collect::Confidence::Proven,
            outcome,
            suppression: None,
            expectation: None,
            test_timeout_multiplier: None,
            elapsed_ms: ms,
            killed_by: None,
            killer: None,
            note: None,
        }
    }

    pub fn timing(build: u64, baseline: u64, wall: u64) -> Timing {
        Timing {
            build: Duration::from_secs(build),
            baseline: Duration::from_secs(baseline),
            wall: Duration::from_secs(wall),
            jobs: 4,
        }
    }

    pub fn binary(package: &str, target: &str, baseline: u64, tests: Option<usize>) -> TestBinary {
        TestBinary {
            path: Utf8PathBuf::from(format!("/target/{target}")),
            functions: None,
            package: package.to_owned(),
            package_id: format!("path+file:///w/{package}#0.0.0"),
            target: target.to_owned(),
            target_kind: String::new(),
            manifest_dir: Utf8PathBuf::from(format!("/w/{package}")),
            linked_sources: None,
            libtest: Some(true),
            baseline: Duration::from_secs(baseline),
            tests,
            budget: None,
            peak: None,
            memory: None,
        }
    }

    pub fn find<'a>(findings: &'a [Finding], code: &str) -> Option<&'a Finding> {
        findings.iter().find(|finding| finding.code == code)
    }
}

/// Fixtures for the workspace-survey tests.
pub mod discover_fixture {
    use camino::Utf8PathBuf;

    use crate::model::{Mutant, Outcome};
    use crate::ops::collect;

    /// Builds a bare-minimum mutant for exercising `report_by_package`, which only looks at the
    /// package name.
    pub fn counting_mutant(package: &str) -> Mutant {
        Mutant {
            id: "aaaaaaaaaaaa".into(),
            ordinal: 1,
            file: (Utf8PathBuf::from("src/lib.rs")).into(),
            package: (package.to_owned()).into(),
            span: 0..1,
            line: 1,
            end_line: 1,
            column: 1,
            mutator: ("relational.gt_to_ge".to_owned()).into(),
            item_path: ("f".to_owned()).into(),
            occurrence: 0,
            replacement_index: 0,
            original: "a > b".into(),
            replacement: "a >= b".into(),
            shape: collect::Shape::Expr,
            confidence: cargo_gamma_engine::ops::collect::Confidence::Proven,
            outcome: Outcome::Survived,
            suppression: None,
            expectation: None,
            test_timeout_multiplier: None,
            elapsed_ms: 0,
            killed_by: None,
            killer: None,
            note: None,
        }
    }
}

/// Reduces arbitrary text to something that can sit inside one line of harness output.
///
/// The property tests over the output parsers splice a well-formed announcement into random
/// surrounding noise and assert it is still found. A generated name carrying a newline would split
/// the line it was spliced into, making the test a statement about a different input than the one
/// it claims to be about, so the alphabet is narrowed to what a test path can actually contain.
#[must_use]
pub fn token(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
        .collect();

    if kept.is_empty() { "t".to_owned() } else { kept }
}

/// Splices `line` into `noise` at `at`, and returns the whole as one stream of output.
///
/// `at` is taken modulo the number of positions available, so a generator that yields any `usize`
/// still lands the line somewhere valid — including before everything and after everything, which
/// are the two positions most likely to catch an off-by-one in a reader.
#[must_use]
pub fn spliced(noise: &[String], line: &str, at: usize) -> String {
    let mut lines: Vec<&str> = noise.iter().map(String::as_str).collect();
    let at = at % lines.len().saturating_add(1);

    lines.insert(at, line);
    lines.join("\n")
}
