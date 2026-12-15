// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Preparing, spawning, adopting, observing, and terminating one process tree.

use core::fmt;
use core::time::Duration;
use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

#[cfg(target_os = "linux")]
use cargo_gamma_unsafe::cgroup::Cgroup;
#[cfg(unix)]
use cargo_gamma_unsafe::group;
#[cfg(unix)]
use cargo_gamma_unsafe::interrupt;
#[cfg(windows)]
use cargo_gamma_unsafe::job::{self, Job};
use cargo_gamma_unsafe::{PlatformError, Situation};

#[cfg(target_os = "macos")]
use crate::descendants;
#[cfg(any(test, feature = "fault-injection"))]
use crate::faults;
#[cfg(target_os = "macos")]
use crate::sampled_memory::Sampler;
use crate::{MemoryRequest, MemoryUsage};

/// How many concurrent child subtrees can be watched for terminal interruption.
#[cfg(unix)]
#[must_use]
pub const fn capacity() -> usize {
    interrupt::capacity()
}

#[cfg(windows)]
// #[gamma::skip(fn_value.bool_true, tag = "timeout", reason = "returning success without releasing the suspended Windows child leaves output collection waiting forever; campaign log 3610")]
fn resume_child(child: u32) -> bool {
    #[cfg(any(test, feature = "fault-injection"))]
    if faults::fired(faults::Fault::JobResume) {
        return false;
    }

    job::release(child)
}

#[cfg(windows)]
// #[gamma::skip(fn_value.ok, tag = "timeout", reason = "skipping assignment and resumption leaves the CREATE_SUSPENDED Windows child waiting forever; campaign log 3361")]
fn assign_and_resume(job: &Job, child: &Child) -> Result<(), PlatformError> {
    #[cfg(any(test, feature = "fault-injection"))]
    let assigned = !faults::fired(faults::Fault::JobAssign) && job.assign(child);
    #[cfg(not(any(test, feature = "fault-injection")))]
    let assigned = job.assign(child);
    if !assigned {
        return Err(PlatformError::new_static(
            Situation::Refused,
            "a Windows job object could not be given the test binary it was created for, so its descendants could not be terminated safely",
        ));
    }

    // The child has been waiting since it was created. It is now inside the new job, where
    // termination can reach every descendant it creates.
    // #[gamma::skip(cond.always_false, reason = "pretending the suspended child was resumed leaves it waiting forever")]
    // #[gamma::skip(cond.always_true, tag = "timeout", reason = "forcing this condition true skips resume_child, leaving the Windows child suspended; campaign log 3922")]
    if resume_child(child.id()) {
        Ok(())
    } else {
        Err(PlatformError::new_static(
            Situation::Refused,
            "a Windows test binary could not be resumed inside the containment boundary holding it",
        ))
    }
}

/// Platforms without a shared interrupt registry have no process-wide watch limit.
#[cfg(not(unix))]
#[must_use]
pub const fn capacity() -> usize {
    usize::MAX
}

/// Reports whether this host contains descendants across process-group/session changes, or why not.
///
/// A process group is not such a boundary: a descendant that calls `setsid` or `setpgid` leaves it,
/// and every later signal to the group misses it. Linux cgroup and Windows job membership is
/// inherited and unaffected by those calls. Linux containment is not a hostile-code sandbox:
/// same-credential code with writable cgroup interfaces can deliberately migrate out of the leaf.
///
/// Settled once and cached, since on Linux the answer involves creating a cgroup and possibly
/// moving this process. A run is expected to ask once, before it copies, builds or executes
/// anything the repository controls, and to say plainly that its containment is best-effort when
/// the answer is an error — the absence is invisible until a test leaves its group and outlives the
/// run holding scratch-tree locks and inherited pipes.
///
/// # Errors
///
/// Returns [`Situation::Unsupported`] carrying the reason this host cannot seal a test subtree. On
/// Linux that is the same standing fact [`support`](crate::support) reports: no cgroup v2 unified
/// hierarchy, no delegated cgroup, no memory controller to hand to children, or a kernel missing
/// the interface files a leaf needs. On every other Unix there is no unprivileged process-tree
/// boundary at all.
#[must_use = "a host that cannot seal a subtree has to be reported before repository code runs"]
#[cfg_attr(
    windows,
    expect(
        clippy::unnecessary_wraps,
        reason = "the cross-platform API reports containment errors, although Windows job objects need no fallible setup"
    )
)]
// #[gamma::skip(fn_value.ok, reason = "Windows containment already returns Ok and the unsupported-platform error branch cannot be compiled and exercised on that target")]
pub fn containment() -> Result<(), PlatformError> {
    #[cfg(target_os = "linux")]
    {
        crate::support()
    }

    #[cfg(windows)]
    {
        // A job object needs no delegation and no privilege, and one is created for every child.
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Err(PlatformError::new_static(
            Situation::Unsupported,
            "this platform offers no unprivileged boundary retaining descendants across session changes, so \
             containment reduces to a process group: a descendant that calls `setsid` escapes it \
             and survives timeout, cancellation and interrupt cleanup",
        ))
    }
}

/// The resource control installed for one spawn, carried through its launch states.
///
/// Created before the child exists because every part of it has to be: a cgroup's `cgroup.procs`
/// must be open before the fork for the child to move itself, a job object's limits must be
/// configured before a process is assigned to it, and on Unix the interrupt handler has to have
/// been told that a group is about to exist before there is one. A job also implies a second thing
/// on Windows — the command is marked to start suspended, so that [`ProcessTree::adopt`] can assign the
/// child to the job and only then let it run.
///
/// Moved into a [`SpawnedCommand`] when the spawn succeeds, then surrendered to
/// [`ProcessTree::adopt`] with that child. This bounds the Unix spawn window: the window closes
/// when the guard is dropped, and the child cannot be separated from the guard while the caller
/// still owes the adoption.
///
/// Not public, and not obtainable on its own. The only way to install containment is [`prepare`],
/// which consumes the command it prepares; see [`PreparedCommand`] for why that matters.
#[cfg_attr(not(unix), derive(Default))]
#[derive(Debug)]
pub(crate) struct SpawnGuard {
    /// The sampled accounting to start once the launch owns its process group.
    #[cfg(target_os = "macos")]
    memory: MemoryRequest,

    /// The interrupt handler's promise not to finish this process until the child is watched.
    ///
    /// Held across the spawn. A signal arriving in that window would otherwise kill this process and
    /// leave the child running in a group nothing had been told about; see
    /// [`cargo_gamma_unsafe::interrupt`] for the protocol that closes it.
    #[cfg(unix)]
    spawning: interrupt::Spawning,

    /// The cgroup leaf the child will place itself in, on the platform that has them.
    ///
    /// Present for every launch the host can seal, whether or not accounting was asked for: the
    /// process group beside it can be left by `setsid`/`setpgid`, which do not change cgroup membership. Absent only where
    /// [`containment`] already reported that this host cannot seal a subtree at all.
    #[cfg(target_os = "linux")]
    cgroup: Option<Cgroup>,

    /// Whether the caller asked for the leaf's memory accounting to be read back.
    ///
    /// A leaf used for containment alone must not have its readings reported as a
    /// measurement to a run that never asked to be measured.
    #[cfg(target_os = "linux")]
    metered: bool,

    /// The job the child will be assigned to, on the platform that has them.
    ///
    /// Its presence is also what says the child was asked to start suspended, and therefore has to
    /// be resumed once it is inside.
    #[cfg(windows)]
    job: Option<Job>,

    /// Whether memory accounting was requested, rather than containment alone.
    #[cfg(windows)]
    metered: bool,
}

impl SpawnGuard {
    /// Whether this launch contains descendants across process-group/session changes.
    ///
    /// False means containment reduces to a Unix process group, which a descendant leaves with
    /// `setsid`. [`containment`] reports this per run, before anything the repository controls has
    /// been executed; this reports the same fact for one launch.
    #[must_use]
    #[cfg_attr(
        not(any(target_os = "linux", windows)),
        expect(
            clippy::unused_self,
            reason = "only the cgroup and job platforms have a boundary to report, and the signature is shared"
        )
    )]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub(crate) const fn sealed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.cgroup.is_some()
        }

        #[cfg(windows)]
        {
            self.job.is_some()
        }

        #[cfg(not(any(target_os = "linux", windows)))]
        {
            false
        }
    }

    /// Closes the interrupt window while a transient spawn refusal backs off, then reopens it.
    ///
    /// # Errors
    ///
    /// Returns [`Situation::Interrupted`] when a terminal signal began taking the run apart during
    /// the wait. The window cannot be reopened then, and the caller must abandon the retry rather
    /// than create a child this process may not outlive.
    #[cfg_attr(
        not(any(unix, test)),
        expect(
            clippy::unnecessary_wraps,
            reason = "the shared API is fallible on Unix, where reopening the interrupt window can fail"
        )
    )]
    pub(crate) fn backoff(self, duration: Duration) -> Result<Self, PlatformError> {
        #[cfg(test)]
        if let Some(error) = tests::BACKOFF_FAILURE.take() {
            return Err(error);
        }
        #[cfg(target_os = "linux")]
        {
            let Self { spawning, cgroup, metered } = self;

            drop(spawning);
            std::thread::sleep(duration);

            Ok(Self {
                spawning: window()?,
                cgroup,
                metered,
            })
        }

        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let Self {
                spawning,
                #[cfg(target_os = "macos")]
                memory,
            } = self;

            drop(spawning);
            std::thread::sleep(duration);

            Ok(Self {
                spawning: window()?,
                #[cfg(target_os = "macos")]
                memory,
            })
        }

        #[cfg(not(unix))]
        {
            std::thread::sleep(duration);

            Ok(self)
        }
    }
}

/// A command that has been prepared for launch, together with the containment prepared for it.
///
/// This type is how "prepared exactly once" is stated in the type system rather than checked at
/// run time. [`prepare`] takes the [`Command`] by value and never gives it back, so from that
/// moment there is no [`Command`] left for anybody to prepare a second time, and no combination of
/// safe calls can produce one: this type hands out no `&mut Command`, and a `Command` cannot be
/// cloned or replaced out of a shared or unique borrow it never grants.
///
/// A second preparation is worth this much trouble because it cannot be made to work. Preparation
/// on Linux appends a pre-exec step that moves the child into one specific cgroup leaf, and a
/// `Command` keeps every step it is given. Two preparations put two steps on one command: the child
/// walks through both leaves while only the second is reported as its boundary, and once the first
/// boundary has been dropped its leaf is gone, so the step fails and takes every later spawn from
/// that command with it. Refusing at run time was the alternative, and any run-time mark on the command
/// — an environment entry, a reserved argument — is one the caller can erase with `env_clear` or
/// rebuild around, which makes it a warning rather than a guarantee.
///
/// A spawn attempt consumes this state. Failure returns it inside [`SpawnFailure`] so a transient
/// refusal can be retried with the same preparation; success advances to [`SpawnedCommand`], which
/// has no spawning operation and can only be adopted. That transition makes it impossible to
/// leave one successful child without adoption and start another from the same boundary.
///
/// `PreparedCommand` intentionally does not implement `UnwindSafe` or `RefUnwindSafe`: on Unix,
/// `std::process::Command` retains `pre_exec` closures whose unwind safety the standard library
/// does not promise.
#[derive(Debug)]
pub struct PreparedCommand {
    /// The prepared command, reachable only by consuming this value through [`Self::spawn`].
    command: Command,

    /// The containment installed for it, moved to [`SpawnedCommand`] on success.
    guard: SpawnGuard,
}

impl PreparedCommand {
    /// Starts the child, with the containment already arranged for it.
    ///
    /// This consumes the prepared state. Success returns the distinct [`SpawnedCommand`] state,
    /// which couples the child to the containment [`ProcessTree::adopt`] must consume. Failure
    /// returns a [`SpawnFailure`] carrying this same preparation so callers can retry without
    /// preparing the command again.
    ///
    /// # Errors
    ///
    /// Returns whatever [`Command::spawn`] returns: the child does not exist, so there is nothing
    /// here to clean up and the returned preparation remains valid for another attempt.
    pub fn spawn(mut self) -> Result<SpawnedCommand, SpawnFailure> {
        match self.command.spawn() {
            Ok(child) => {
                let Self { command: _spawned, guard } = self;

                Ok(SpawnedCommand {
                    child: Some(child),
                    guard: Some(guard),
                })
            }
            Err(cause) => Err(SpawnFailure {
                cause,
                prepared: Box::new(self),
            }),
        }
    }

    /// Whether this launch contains descendants across process-group/session changes.
    ///
    /// False means containment reduces to a Unix process group, which a descendant leaves with
    /// `setsid`. [`containment`] says so once per run, before anything the repository controls has
    /// been executed; this reports the same fact for one launch.
    #[must_use]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub const fn sealed(&self) -> bool {
        self.guard.sealed()
    }

    /// Closes the interrupt window while a transient resource-related spawn failure backs off,
    /// then reopens it.
    ///
    /// Taken and returned by value so that the wait cannot happen with the window still open: the
    /// caller has nothing to spawn from until the window is back. The caller must classify
    /// [`SpawnFailure::cause`] before choosing this path; permanent launch failures must be
    /// propagated rather than retried.
    ///
    /// # Errors
    ///
    /// Returns [`Situation::Interrupted`] when a terminal signal began taking the run apart during
    /// the wait. The window cannot be reopened then, and the caller must abandon the retry rather
    /// than create a child this process may not outlive.
    pub fn backoff(self, duration: Duration) -> Result<Self, PlatformError> {
        let Self { command, guard } = self;

        Ok(Self {
            command,
            guard: guard.backoff(duration)?,
        })
    }
}

/// A successful spawn waiting to be adopted into a [`ProcessTree`].
///
/// This is the post-spawn state of [`PreparedCommand`]. It owns both the live child and the
/// containment prepared for that exact launch, so safe code cannot reuse the preparation or pair
/// the child with another boundary. [`ProcessTree::adopt`] consumes the bundle; dropping it before
/// adoption terminates the contained subtree and reaps its leader. Do not independently reap the
/// child's numeric PID while this value owns the child.
#[must_use = "a spawned child must be adopted so its process tree remains contained"]
#[derive(Debug)]
pub struct SpawnedCommand {
    child: Option<Child>,
    guard: Option<SpawnGuard>,
}

impl SpawnedCommand {
    /// Returns the operating-system identifier of the child awaiting adoption.
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child
            .as_ref()
            .expect("a spawned command retains its child until adoption consumes it")
            .id()
    }

    /// Takes the child and its guard while leaving the cleanup-on-drop state empty.
    fn into_parts(mut self) -> (Child, SpawnGuard) {
        let child = self
            .child
            .take()
            .expect("a spawned command retains its child until adoption consumes it");
        let guard = self
            .guard
            .take()
            .expect("a spawned command retains its containment guard until adoption consumes it");

        (child, guard)
    }
}

impl Drop for SpawnedCommand {
    fn drop(&mut self) {
        if let (Some(mut child), Some(guard)) = (self.child.take(), self.guard.take()) {
            let _abandoned = abandon(&mut child, &guard);
        }
    }
}

/// A failed spawn together with the preparation that can be retried.
///
/// The child does not exist when this is returned. [`Self::into_parts`] recovers both the kernel's
/// reason and the unchanged [`PreparedCommand`]. Callers classify the reason and may back off and
/// try the same prepared launch again only for transient resource-related failures.
///
/// No unwind-safety auto-trait is promised because the operating-system error representation is
/// outside this crate's control.
#[derive(Debug)]
pub struct SpawnFailure {
    cause: io::Error,
    prepared: Box<PreparedCommand>,
}

impl SpawnFailure {
    /// Borrows the operating-system error that prevented the spawn.
    #[must_use]
    pub const fn cause(&self) -> &io::Error {
        &self.cause
    }

    /// Recovers the failure and the preparation that can be retried when the error is transient.
    #[must_use]
    pub fn into_parts(self) -> (io::Error, PreparedCommand) {
        (self.cause, *self.prepared)
    }
}

impl fmt::Display for SpawnFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(f)
    }
}

impl std::error::Error for SpawnFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Why a command could not be run to completion inside a process-tree boundary.
///
/// No unwind-safety auto-trait is promised because both variants retain platform or
/// operating-system errors whose representations are outside this crate's control.
#[derive(Debug)]
pub enum OutputError {
    /// The boundary could not be prepared or could not adopt the spawned child.
    Containment(PlatformError),

    /// Spawning, waiting for, or reading from the child failed.
    Io(io::Error),
}

impl OutputError {
    /// Returns the original status and bounded streams when capture exceeded a byte limit.
    ///
    /// Other I/O and containment failures return `None`. To inspect an error from
    /// [`ProcessTree::wait_with_output_bounded`], first convert it with [`Self::from`].
    #[inline]
    #[must_use]
    pub fn captured_output(&self) -> Option<&Output> {
        let Self::Io(cause) = self else { return None };
        cause
            .get_ref()?
            .downcast_ref::<CaptureLimitExceeded>()
            .map(|overflow| &overflow.output.0)
    }
}

impl fmt::Display for OutputError {
    #[expect(clippy::renamed_function_params, reason = "`f` is less clear than `formatter`")]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Containment(cause) => cause.fmt(formatter),
            Self::Io(cause) => cause.fmt(formatter),
        }
    }
}

impl std::error::Error for OutputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Containment(cause) => Some(cause),
            Self::Io(cause) => Some(cause),
        }
    }
}

impl From<PlatformError> for OutputError {
    fn from(cause: PlatformError) -> Self {
        Self::Containment(cause)
    }
}

impl From<io::Error> for OutputError {
    fn from(cause: io::Error) -> Self {
        Self::Io(cause)
    }
}

#[ohno::error]
#[display("{output}")]
pub(crate) struct CaptureLimitExceeded {
    output: CapturedOutput,
}

struct CapturedOutput(Output);

impl fmt::Debug for CapturedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedOutput")
            .field("status", &self.0.status)
            .field("stdout_bytes", &self.0.stdout.len())
            .field("stderr_bytes", &self.0.stderr.len())
            .finish()
    }
}

impl fmt::Display for CapturedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const PREVIEW_BYTES: usize = 1024;
        let omitted = self.0.stderr.len().saturating_sub(PREVIEW_BYTES);
        write!(
            f,
            "child output exceeded its capture limit ({}); stderr tail:\n{}",
            self.0.status,
            if omitted == 0 { "" } else { "[earlier stderr omitted]\n" },
        )?;
        f.write_str(&String::from_utf8_lossy(&self.0.stderr[omitted..]))
    }
}

/// Runs a command inside a process-tree boundary with bounded output capture.
///
/// This is the contained equivalent of [`Command::output`]. Standard input is disconnected and
/// stdout retains at most 64 MiB and stderr its last 64 KiB. Exceeding either limit returns an
/// error recoverable through [`OutputError::captured_output`], never successful truncated output.
/// The streams are drained concurrently while the child runs,
/// so either one may exceed the operating system's pipe capacity without deadlocking the other.
/// Once the leader exits, its descendants are terminated before their inherited pipe handles are
/// drained to end of file.
///
/// # Errors
///
/// Returns [`OutputError::Containment`] when the boundary cannot be prepared or cannot adopt the
/// child, and [`OutputError::Io`] when spawning, waiting, reading a pipe, or creating or joining a
/// reader thread fails.
pub fn output(command: Command, request: MemoryRequest) -> Result<Output, OutputError> {
    output_with(command, request, prepare)
}

/// Captures a contained command with caller-selected byte limits.
///
/// Stdout retains a prefix and stderr a tail. Both streams continue draining after their limits
/// are reached so the child can exit normally.
///
/// # Errors
///
/// Returns the same failures as [`output`], including recoverable bounded output inside
/// [`OutputError::Io`] when either stream exceeds its limit.
#[inline]
pub fn output_bounded(command: Command, request: MemoryRequest, stdout_limit: usize, stderr_limit: usize) -> Result<Output, OutputError> {
    output_with_limits(command, request, prepare, stdout_limit, stderr_limit)
}

fn output_with(
    command: Command,
    request: MemoryRequest,
    prepare_command: impl FnOnce(Command, MemoryRequest) -> Result<PreparedCommand, PlatformError>,
) -> Result<Output, OutputError> {
    output_with_limits(command, request, prepare_command, STDOUT_CAPTURE_LIMIT, STDERR_CAPTURE_LIMIT)
}

fn output_with_limits(
    mut command: Command,
    request: MemoryRequest,
    prepare_command: impl FnOnce(Command, MemoryRequest) -> Result<PreparedCommand, PlatformError>,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<Output, OutputError> {
    let _ = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let prepared = prepare_command(command, request)?;
    let spawned = prepared.spawn().map_err(|failure| {
        let (cause, _prepared) = failure.into_parts();

        OutputError::Io(cause)
    })?;
    let subtree = ProcessTree::adopt(spawned)?;

    subtree
        .wait_with_output_bounded(stdout_limit, stderr_limit)
        .map_err(OutputError::Io)
}

/// Arranges for a child's descendants to be killable along with it, and accounted for.
///
/// Called before spawning, because on Unix the containment has to be requested as part of the
/// spawn itself, and because the interrupt window this opens is only worth anything if it is open
/// before the child exists.
///
/// Containment is not conditional on `request`. A process group alone is escapable — a descendant
/// that calls `setsid` leaves it and survives every later signal to it — so every Windows launch
/// enters a job and every Linux launch attempts to enter a cgroup leaf whether or not anything is
/// being measured. An unmetered Linux launch may fall back to best-effort process-group containment
/// only when the host has no supported cgroup facility; [`containment`] reports that host-wide
/// limitation before repository-controlled code runs. What `request` decides is whether accounting
/// is required and whether the boundary's readings are reported as a measurement.
///
/// The command is taken by value and returned only as a [`PreparedCommand`], which is what makes a
/// second preparation of it impossible rather than merely detected: preparation appends a pre-exec
/// step naming one particular boundary, `Command` accumulates every step it is given, and a command
/// carrying two of them cannot be launched correctly. Retrying a spawn does not require preparing
/// again — [`PreparedCommand::backoff`] carries the whole launch across the wait.
///
/// # Errors
///
/// Returns [`Situation::Unsupported`] when `request` asked for measurement or a ceiling and this
/// host has no facility that can provide one. A run that asked to be protected and silently was not
/// is the failure this reports rather than swallows: the user would believe the machine was
/// bounded, and find out otherwise only when it was not.
///
/// Returns [`Situation::Refused`] when this host does have a boundary to give and this launch could
/// not be given one — a leaf that could not be created or armed, a job that could not be created,
/// terminal-signal protection that could not be installed. The launch is refused rather than
/// degraded, because a caller told that containment succeeded must not be handed an escapable
/// boundary; one refused launch costs one mutant, and a silent degradation costs the guarantee.
///
/// Returns [`Situation::Interrupted`] when an interrupt has already begun taking the run apart,
/// since a process free to die at the next instruction must not create a child that would outlive
/// it.
///
/// A host that can seal nothing at all — every Unix that is not Linux — is not an error here.
/// Containment degrades to the process group, and [`containment`] is what reports that, once,
/// before any repository-controlled code has run.
///
/// # Examples
///
/// A command is built, prepared once, spawned, and surrendered along with its child:
///
/// ```no_run
/// use std::process::Command;
///
/// use cargo_gamma_process::{MemoryRequest, ProcessTree, prepare};
///
/// # fn run() -> Result<(), Box<dyn std::error::Error>> {
/// let prepared = prepare(Command::new("true"), MemoryRequest::default())?;
/// let spawned = prepared.spawn()?;
/// let subtree = ProcessTree::adopt(spawned)?;
/// # drop(subtree);
/// # Ok(())
/// # }
/// ```
///
/// Preparing one command twice does not compile, which is what taking it by value buys: after the
/// first preparation there is no command left to hand over again. This example is the one above
/// with the second preparation added, so it fails to build for that reason and no other:
///
/// ```compile_fail
/// use std::process::Command;
///
/// use cargo_gamma_process::{MemoryRequest, prepare};
///
/// let command = Command::new("true");
/// let first = prepare(command, MemoryRequest::default()).expect("containment");
/// let second = prepare(command, MemoryRequest::default());
/// ```
///
/// A successful spawn also consumes its preparation, so another child cannot be started before the
/// first one has been adopted:
///
/// ```compile_fail
/// use std::process::Command;
///
/// use cargo_gamma_process::{MemoryRequest, prepare};
///
/// let prepared = prepare(Command::new("true"), MemoryRequest::default()).expect("containment");
/// let spawned = prepared.spawn().expect("spawn");
/// let another = prepared.spawn();
/// ```
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn prepare(command: Command, request: MemoryRequest) -> Result<PreparedCommand, PlatformError> {
    // Rebound as a unique borrow for the platform arms below, which reach into the command to add
    // the pre-exec step or the suspended-start flag. The value itself never leaves this function
    // except inside a `PreparedCommand`, which is what the one-preparation rule rests on.
    #[cfg_attr(
        not(any(unix, windows)),
        expect(unused_mut, reason = "only the platforms with a boundary reach into the command")
    )]
    let mut command = command;

    #[cfg(any(test, feature = "fault-injection"))]
    if faults::fired(faults::Fault::Prepare) {
        return Err(PlatformError::new_static(
            Situation::Refused,
            "the containment a test asked to fail could not be installed",
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;

        interrupt::arm().map_err(|cause| {
            PlatformError::because_static(Situation::Refused, "terminal-signal protection could not be installed", cause)
        })?;

        // The child leads its own process group, so a later signal to the negated group id reaches
        // every descendant that has not deliberately left the group. Without this the child shares
        // this process's group, and signalling the group would kill the run itself.
        let _ = command.process_group(0);
    }

    #[cfg(target_os = "linux")]
    {
        #[cfg(any(test, feature = "fault-injection"))]
        if faults::fired(faults::Fault::Boundary) {
            return Err(PlatformError::new_static(
                Situation::Refused,
                "the accounting boundary a test asked to fail could not be created",
            ));
        }

        // Attempted for every launch, not only for a metered one. Test listing asks
        // for no accounting and still runs repository-controlled code, and a process group is not a
        // boundary that retains descendants across process-group/session changes.
        let cgroup = if request.wanted() {
            Some(Cgroup::create(request.limit)?)
        } else {
            // Unsupported containment is the expected unmetered fallback, so inspect the cached
            // capability without constructing and discarding a backtrace-bearing error per child.
            Cgroup::create_unmetered_if_supported()?
        };

        if let Some(cgroup) = cgroup.as_ref() {
            cgroup.arm(&mut command)?;
        }

        // Opened last, once every fallible piece of setup is behind us. An open window defers the
        // whole run's response to `Ctrl-C`, so it is worth no more than it has to be: creating a
        // cgroup is several filesystem writes and, on the first contained spawn, can be a process
        // migration, none of which can produce a child. Nothing exists to protect until `spawn`.
        let spawning = window()?;

        Ok(PreparedCommand {
            command,
            guard: SpawnGuard {
                spawning,
                cgroup,
                metered: request.wanted(),
            },
        })
    }

    #[cfg(windows)]
    {
        // A job is the whole of Windows containment, so a launch that cannot have one is refused
        // rather than run with its descendants unreachable. Nesting has been permitted since
        // Windows 8, so this is a genuine host failure rather than the ordinary case of a run
        // started inside somebody else's job.
        #[cfg(any(test, feature = "fault-injection"))]
        let job = if faults::fired(faults::Fault::JobCreate) {
            None
        } else {
            Job::create(request.limit)
        };
        #[cfg(not(any(test, feature = "fault-injection")))]
        let job = Job::create(request.limit);
        let Some(job) = job else {
            return Err(PlatformError::new_static(
                Situation::Refused,
                "a Windows job object could not be created, so this test binary's descendants could not be contained",
            ));
        };

        // The child starts suspended so that it is inside the job before it executes an
        // instruction. Assigning an already-running process would leave it a window in which it is
        // bounded by nothing, and a test that allocates immediately — the one shape a ceiling
        // exists for — would spend that window doing exactly that.
        // #[gamma::skip(stmt.delete_call, reason = "without suspended creation the child can allocate or spawn descendants before the job and its limits are assigned")]
        job::start_suspended(&mut command);

        Ok(PreparedCommand {
            command,
            guard: SpawnGuard {
                // #[gamma::skip(option.some_to_none, reason = "dropping the only Windows job handle leaves a suspended child that cannot be resumed or cleaned up")]
                job: Some(job),
                metered: request.wanted(),
            },
        })
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        if request.wanted() {
            crate::support()?;
        }

        #[cfg(unix)]
        {
            Ok(PreparedCommand {
                command,
                guard: SpawnGuard {
                    spawning: window()?,
                    #[cfg(target_os = "macos")]
                    memory: request,
                },
            })
        }

        #[cfg(not(unix))]
        {
            Ok(PreparedCommand {
                command,
                guard: SpawnGuard::default(),
            })
        }
    }
}

/// Opens the window in which a child may exist that no interrupt can yet reach.
///
/// Taken as late as possible — after every fallible piece of containment setup and immediately
/// before the caller spawns — because a handler that finds it open kills what it can see and then
/// declines to die, so the run absorbs `Ctrl-C` for as long as any window is held. The check is the
/// spawner's half of the handshake: a caller told the run is already being interrupted must create
/// nothing, since the process is free to die at the next instruction.
#[cfg(unix)]
fn window() -> Result<interrupt::Spawning, PlatformError> {
    #[cfg(any(test, feature = "fault-injection"))]
    if faults::fired(faults::Fault::Window) {
        return Err(interrupted());
    }

    let spawning = interrupt::spawning();

    if spawning.interrupted() {
        return Err(interrupted());
    }

    Ok(spawning)
}

/// The one refusal that is neither the host's fault nor this launch's: the run is already dying.
#[cfg(unix)]
fn interrupted() -> PlatformError {
    PlatformError::new_static(
        Situation::Interrupted,
        "the run is being interrupted, so nothing further was started",
    )
}

/// A handle on a spawned child's whole subtree.
///
/// Created from an already-spawned child, and used once when the run decides the mutant has hung.
/// This handle owns the child's wait right. Callers must not independently reap its numeric PID
/// concurrently with observation or termination. A completed external reap is detected by the next
/// observation.
#[derive(Debug)]
pub struct ProcessTree {
    /// Stopped and joined before releasing or reaping the numeric group identity.
    #[cfg(target_os = "macos")]
    sampler: Option<Sampler>,

    /// The leader retained until this subtree is observed or terminated.
    child: Option<Child>,

    /// Whether cleanup failed or lost the leader before proving inherited pipes were closed.
    output_cleanup_unproven: bool,

    /// The process group the child leads, on the platform that has them.
    ///
    /// Absent when the child's id does not fit a signal's idea of one, which cannot happen on any
    /// real system but is not worth an unchecked conversion to assume.
    #[cfg(unix)]
    group: Option<i32>,

    /// Where this child's group sits in the list an interrupt walks, released when it is killed.
    #[cfg(unix)]
    slot: Option<usize>,

    /// The cgroup leaf holding and, when asked, accounting for this subtree.
    ///
    /// Present for every launch on a host that can seal one, whether or not accounting was
    /// requested: it retains descendants across `setsid`/`setpgid`, not deliberate migration through
    /// writable cgroup interfaces.
    #[cfg(target_os = "linux")]
    cgroup: Option<Cgroup>,

    /// Whether the caller asked for the leaf's memory accounting.
    #[cfg(target_os = "linux")]
    metered: bool,

    /// The dedicated job the child was placed in, on the platform that has them.
    ///
    /// Absent only in tests; production launches are refused when a job cannot be created.
    #[cfg(windows)]
    job: Option<Job>,

    /// Whether the caller asked for the job's memory accounting.
    #[cfg(windows)]
    metered: bool,
}

impl ProcessTree {
    /// Takes hold of a freshly spawned child, together with whatever [`prepare`] set up for it.
    ///
    /// The whole post-spawn state is surrendered, not just the child. [`PreparedCommand::spawn`]
    /// already consumed the preparation to create this bundle, so there is no prepared command
    /// left that could launch a sibling before this child is contained.
    ///
    /// On Windows this is also where the child is let go: it was created suspended so that it
    /// could be placed inside its job before running, and it stays that way until this puts it
    /// there.
    ///
    /// # Errors
    ///
    /// Returns [`Situation::Refused`] when the containment could not be applied to the child that
    /// was just spawned: a process id that does not fit a signal's idea of a group, an interrupt
    /// registry with no free slot, a job that would not take the child or would not let it out of
    /// suspension. This method ends and reaps that child before returning: it is not safe to hand a
    /// caller a group leader it cannot watch, because a later cleanup would no longer be able to
    /// prove that its numeric group id still belongs to this run.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            unused_mut,
            reason = "only the cgroup platform records the interrupt slot inside the leaf it \
                      watches, which is what needs the guard's cgroup uniquely; the signature is \
                      shared"
        )
    )]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn adopt(spawned: SpawnedCommand) -> Result<Self, PlatformError> {
        let (mut child, mut guard) = spawned.into_parts();

        #[cfg(any(test, feature = "fault-injection"))]
        if faults::fired(faults::Fault::Adopt) {
            return Err(abandoning(
                PlatformError::new_static(
                    Situation::Refused,
                    "the accounting boundary a test asked to fail would not take the child",
                ),
                &mut child,
                &guard,
            ));
        }

        #[cfg(unix)]
        {
            let group = match group_id(child.id()) {
                Ok(group) => group,
                Err(reason) => {
                    return Err(abandoning(reason, &mut child, &guard));
                }
            };

            // Registered so that an interrupt can reach it. A run cut off at the terminal takes its
            // children with it only while they share its group; since they lead their own, the
            // only thing that still knows about them is this list.
            //
            // The window `prepare` opened is still open here, which is what makes the registration
            // safe rather than merely quick: a handler that ran between the spawn and this line
            // could not have finished the process, and `watch` kills the group itself if one did
            // begin. The window closes when the guard is dropped at the end of this function.
            //
            // A registration that does not take is a refusal rather than a detail to store: the
            // child would run in a group of its own that no interrupt could reach, which is exactly
            // the leak this containment exists to close. `adopt` ends the child on this error,
            // so refusing here costs one mutant and leaks nothing.
            #[cfg(target_os = "linux")]
            let watched = guard.spawning.watch_cgroup(group, guard.cgroup.as_mut());
            #[cfg(not(target_os = "linux"))]
            let watched = guard.spawning.watch(group);

            #[cfg(any(test, feature = "fault-injection"))]
            let watched = if faults::fired(faults::Fault::Watch) {
                if let Some(slot) = watched {
                    interrupt::forget(slot, group);
                }
                None
            } else {
                watched
            };

            let Some(slot) = watched else {
                return Err(abandoning(
                    PlatformError::new(
                        Situation::Refused,
                        format!(
                            "process group {group} could not be watched for interrupts, so the child would have outlived a cancelled run"
                        ),
                    ),
                    &mut child,
                    &guard,
                ));
            };

            #[cfg(target_os = "linux")]
            {
                Ok(Self {
                    child: Some(child),
                    output_cleanup_unproven: false,
                    group: Some(group),
                    slot: Some(slot),
                    cgroup: guard.cgroup,
                    metered: guard.metered,
                })
            }

            #[cfg(not(target_os = "linux"))]
            {
                #[cfg(target_os = "macos")]
                let sampler = start_sampler(&mut child, &guard, group, slot)?;

                Ok(Self {
                    child: Some(child),
                    output_cleanup_unproven: false,
                    group: Some(group),
                    slot: Some(slot),
                    #[cfg(target_os = "macos")]
                    sampler,
                })
            }
        }

        #[cfg(windows)]
        {
            if let Some(job) = guard.job.as_ref()
                && let Err(refusal) = assign_and_resume(job, &child)
            {
                return Err(abandoning(refusal, &mut child, &guard));
            }

            Ok(Self {
                child: Some(child),
                output_cleanup_unproven: bool::default(),
                job: guard.job,
                metered: guard.metered,
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            let SpawnGuard {} = guard;

            Ok(Self {
                child: Some(child),
                output_cleanup_unproven: false,
            })
        }
    }

    /// Takes the child's stdout pipe before observation starts.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut()?.stdout.take()
    }

    /// Takes the child's stderr pipe before observation starts.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut()?.stderr.take()
    }

    /// Waits for the subtree to finish and captures both output streams without pipe deadlock.
    ///
    /// Each present pipe is drained on its own thread while the leader runs. After the leader exits,
    /// [`Self::observe`] terminates descendants before reaping it, which closes pipe handles those
    /// descendants inherited before this waits for the readers to reach end of file.
    ///
    /// This method accepts missing pipes and reports them as empty output, matching
    /// [`Child::wait_with_output`]. [`output`] arranges for both pipes to be present.
    ///
    /// # Errors
    ///
    /// Returns the operating system's reason when a reader thread could not be created, an output
    /// stream could not be read, the platform's subtree boundary or Unix process group could not
    /// be terminated, or the child could not be observed or reaped. A reader-thread panic is
    /// reported as [`io::ErrorKind::Other`].
    #[inline]
    pub fn wait_with_output(self) -> io::Result<Output> {
        self.wait_with_output_bounded(STDOUT_CAPTURE_LIMIT, STDERR_CAPTURE_LIMIT)
    }

    /// Waits with explicit stdout-prefix and stderr-tail byte limits.
    ///
    /// # Errors
    ///
    /// Returns the same failures as [`Self::wait_with_output`]. If either limit is exceeded,
    /// converting the I/O error to [`OutputError`] allows [`OutputError::captured_output`]
    /// to recover the original exit status and bounded diagnostic output.
    pub fn wait_with_output_bounded(self, stdout_limit: usize, stderr_limit: usize) -> io::Result<Output> {
        self.wait_with_output_using_limits(
            |pipe| output_reader_bounded(pipe, STDOUT_READER_THREAD, stdout_limit, false),
            |pipe| output_reader_bounded(pipe, STDERR_READER_THREAD, stderr_limit, true),
            stdout_limit,
            stderr_limit,
        )
    }

    #[cfg(test)]
    fn wait_with_output_using(
        self,
        start_stdout: impl FnOnce(Option<ChildStdout>) -> io::Result<Option<OutputReader>>,
        start_stderr: impl FnOnce(Option<ChildStderr>) -> io::Result<Option<OutputReader>>,
    ) -> io::Result<Output> {
        self.wait_with_output_using_limits(start_stdout, start_stderr, STDOUT_CAPTURE_LIMIT, STDERR_CAPTURE_LIMIT)
    }

    fn wait_with_output_using_limits(
        mut self,
        start_stdout: impl FnOnce(Option<ChildStdout>) -> io::Result<Option<OutputReader>>,
        start_stderr: impl FnOnce(Option<ChildStderr>) -> io::Result<Option<OutputReader>>,
        stdout_limit: usize,
        stderr_limit: usize,
    ) -> io::Result<Output> {
        let stdout = start_stdout(self.take_stdout())?;
        #[cfg(any(test, feature = "fault-injection"))]
        let stderr = if faults::fired(faults::Fault::StderrReader) {
            Err(io::Error::other("stderr reader creation failed as requested by a test"))
        } else {
            start_stderr(self.take_stderr())
        };
        #[cfg(not(any(test, feature = "fault-injection")))]
        let stderr = start_stderr(self.take_stderr());
        let stderr = match stderr {
            Ok(stderr) => stderr,
            Err(cause) => {
                if let Err(cleanup) = self.terminate() {
                    return Err(discard_output_before_error(cleanup, stdout.as_ref(), None));
                }
                let _stdout = join_output_reader(stdout, STDOUT_STREAM)?;

                return Err(cause);
            }
        };

        let status = match wait_for_output(&mut self) {
            Ok(status) => Ok(status),
            Err(cause) => {
                if self.output_cleanup_unproven {
                    // Cleanup could not prove that descendants released their pipe handles.
                    return Err(discard_output_before_error(cause, stdout.as_ref(), stderr.as_ref()));
                }

                if let Err(cleanup) = self.terminate() {
                    return Err(discard_output_before_error(cleanup, stdout.as_ref(), stderr.as_ref()));
                }

                Err(cause)
            }
        };

        // Both joins are attempted before either result is returned. If one reader failed, the
        // other must still be allowed to finish rather than being detached from this lifecycle.
        let stdout = join_output_reader(stdout, STDOUT_STREAM);
        let stderr = join_output_reader(stderr, STDERR_STREAM);

        let mut output = Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        };
        if output.stdout.len() > stdout_limit || output.stderr.len() > stderr_limit {
            output.stdout.truncate(stdout_limit);
            let discarded = output.stderr.len().saturating_sub(stderr_limit);
            output.stderr.drain(..discarded);
            return Err(io::Error::other(CaptureLimitExceeded::new(CapturedOutput(output))));
        }
        Ok(output)
    }

    /// Whether this subtree is contained across process-group/session changes.
    ///
    /// False means containment reduced to the Unix process group for this launch, which a
    /// descendant leaves with `setsid`. [`containment`] reports the same fact for the host once,
    /// before anything the repository controls has run.
    #[must_use]
    #[cfg_attr(
        not(any(target_os = "linux", windows)),
        expect(
            clippy::unused_self,
            reason = "only the cgroup and job platforms have a boundary to report, and the signature is shared"
        )
    )]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub const fn sealed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.cgroup.is_some()
        }

        #[cfg(windows)]
        {
            self.job.is_some()
        }

        #[cfg(not(any(target_os = "linux", windows)))]
        {
            false
        }
    }

    /// What the platform accounted for, read once the subtree has finished.
    ///
    /// A leaf or a job now exists for containment alone, so a run that asked for no accounting is
    /// told nothing rather than handed a reading it never requested and would read as a
    /// measurement.
    #[must_use]
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos", windows)),
        expect(
            clippy::unused_self,
            reason = "only the cgroup and job paths have anything to read, and the signature is shared"
        )
    )]
    pub fn usage(&self) -> MemoryUsage {
        #[cfg(target_os = "linux")]
        {
            usage_from_reading(self.cgroup.as_ref().filter(|_leaf| self.metered).map(Cgroup::usage))
        }

        #[cfg(windows)]
        {
            self.job.as_ref().filter(|_| self.metered).map_or_else(MemoryUsage::default, |job| {
                let (peak, exhausted) = job.usage();

                MemoryUsage { peak, exhausted }
            })
        }

        #[cfg(target_os = "macos")]
        {
            self.sampler.as_ref().map_or_else(MemoryUsage::default, Sampler::usage)
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            MemoryUsage::default()
        }
    }

    /// Stops an interrupt from reaching this subtree.
    ///
    /// This is always called before reaping or draining output. A watch slot holds a numeric
    /// process-group id, and leaving it active after the leader is reaped could make a later
    /// interrupt signal a reused id.
    ///
    /// On Linux the cgroup's own kill descriptor was published into the same slot, and handing it
    /// back safely — after waiting for any signal-handler sweep still using it — is the cgroup's
    /// business rather than this one's: it happens when the leaf is dropped, whether or not this
    /// ever ran.
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unused_self,
            clippy::needless_pass_by_ref_mut,
            clippy::missing_const_for_fn,
            reason = "only the Unix watch list has a slot to hand back, and the signature is shared"
        )
    )]
    // #[gamma::skip(fn_value.unit, reason = "the shared method is necessarily empty on non-Unix targets; Unix tests assert that it removes the exact watched slot")]
    fn release(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(sampler) = self.sampler.as_mut() {
            // Normal observation/termination already collected any sampler error. Revocation
            // and drop still have to join before a group id can be reused.
            let _stopped = sampler.finish(false);
        }

        #[cfg(unix)]
        if let Some((slot, group)) = self.slot.take().zip(self.group) {
            // Named as well as numbered, so that a slot an interrupt already emptied and some
            // later spawn has since claimed is left to its new owner rather than cleared.
            interrupt::forget(slot, group);
        }
    }

    /// Revokes every capability that names this subtree by a number another process can be given.
    ///
    /// Called when an observation proved the leader was already reaped by somebody else. From that
    /// instant its pid and its process-group id are free, so a later `killpg` or `Child::kill`
    /// naming either of them could reach an unrelated replacement.
    ///
    /// The boundary that names a directory rather than a number is swept first, because it is the
    /// only capability that can still reach a descendant of the subtree that really was this run's
    /// — and this is the last moment at which that remains true.
    #[cfg(unix)]
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            clippy::unnecessary_wraps,
            reason = "Linux can fail boundary cleanup, and all Unix call sites share this result"
        )
    )]
    fn revoke_group(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        let boundary_killed = self.cgroup.as_ref().map_or(Ok(()), Cgroup::kill);

        self.release();
        self.group = None;

        #[cfg(target_os = "linux")]
        return boundary_killed;

        #[cfg(not(target_os = "linux"))]
        Ok(())
    }

    /// Observes a completed child, kills survivors, and only then reaps its leader.
    ///
    /// Unix uses `waitid(WNOWAIT)` to observe the exit without freeing the leader's pid or group
    /// id. That keeps `killpg` tied to this subtree even if this thread is preempted. The actual
    /// reap is deliberately internal to this lifecycle operation, so callers cannot restore a
    /// post-reap cleanup window by accident.
    ///
    /// # Errors
    ///
    /// Returns the operating system's reason when the leader could not be observed, and
    /// [`io::ErrorKind::Other`] when this subtree's leader has already been reaped through an
    /// earlier call.
    ///
    /// A Unix `ECHILD` is the one error that is also a fact about the run: another waiter consumed
    /// the leader, so its pid and process-group id may already belong to somebody else. Every
    /// capability naming either of them is revoked before this returns, and every later lifecycle
    /// call on this subtree then reports an already-reaped leader rather than signalling a stranger.
    // #[gamma::skip(fn_value.ok, reason = "returning without observing and cleaning the process tree leaves descendants running and their output readers blocked")]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub fn observe(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(target_os = "macos")]
        if let Some(sampler) = self.sampler.as_mut() {
            sampler.check().map_err(|cause| sampler_failure(&cause))?;
        }

        let mut child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("the subtree leader was already reaped"))?;

        #[cfg(unix)]
        {
            let observed = match group::exited(child.id()) {
                Ok(observed) => observed,
                Err(cause) => {
                    if group::is_no_child_to_wait_for(&cause) {
                        self.output_cleanup_unproven = true;
                        let revoked = self.revoke_group();

                        // Dropped rather than restored. `Child` holds nothing but a pid the kernel
                        // has already released, and every later lifecycle step — `terminate`,
                        // `kill`, the drop — would signal it. Letting it go is what makes those
                        // steps report an already-reaped leader instead of reaching a stranger.
                        drop(child);

                        return Err(with_cleanup_failure(cause, revoked));
                    }

                    self.child = Some(child);

                    return Err(cause);
                }
            };

            #[cfg(target_os = "macos")]
            if observed
                && let Some(sampler) = self.sampler.as_mut()
                && let Err(cause) = sampler.finish(true)
            {
                self.child = Some(child);
                return Err(sampler_failure(&cause));
            }

            match cleanup_after_observation(
                observed,
                || {
                    let swept = self.sweep(true);
                    self.release();

                    swept
                },
                || child.wait(),
            ) {
                Observation::Pending => {
                    self.child = Some(child);
                    Ok(None)
                }
                Observation::Reaped(status) => Ok(Some(status)),
                Observation::CleanupFailed(cause) => {
                    self.output_cleanup_unproven = true;
                    Err(cause)
                }
                Observation::ReapFailed(cause) => {
                    if group::is_no_child_to_wait_for(&cause) {
                        self.output_cleanup_unproven = true;
                        let revoked = self.revoke_group();
                        drop(child);
                        Err(with_cleanup_failure(cause, revoked))
                    } else {
                        self.child = Some(child);
                        Err(cause)
                    }
                }
            }
        }

        #[cfg(not(unix))]
        {
            #[cfg(any(test, feature = "fault-injection"))]
            let status = if faults::fired(faults::Fault::TryWait) {
                Err(io::Error::other("child status failed as requested by a test"))
            } else {
                child.try_wait()
            };
            #[cfg(not(any(test, feature = "fault-injection")))]
            let status = child.try_wait();
            let status = match status {
                Ok(status) => status,
                Err(cause) => {
                    self.child = Some(child);

                    return Err(cause);
                }
            };

            if status.is_some() {
                // Windows jobs retain object handles rather than numeric process identifiers, and
                // platforms without groups have no identifier that a sweep could reuse.
                let swept = self.sweep(
                    // #[gamma::skip(literal.bool_flip, reason = "This non-Unix observation branch sweeps a Windows job or an identifier-free platform; sweep consults leader_exited only for Unix process groups, so this argument has no effect here.", tag = "equivalent")]
                    true,
                );

                if let Err(cause) = swept {
                    self.output_cleanup_unproven = true;
                    return Err(cause);
                }
            } else {
                self.child = Some(child);
            }

            Ok(status)
        }
    }

    /// Whether an interrupt can no longer reach this subtree through the watch list.
    ///
    /// Lets callers assert that release precedes output draining. The ordering is the one thing
    /// both reap paths guarantee, and it is the kind of ordering a later edit reverses without
    /// noticing.
    #[must_use]
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unused_self,
            reason = "only the Unix watch list has a registration to give up, and the signature is shared"
        )
    )]
    pub const fn released(&self) -> bool {
        #[cfg(unix)]
        {
            self.slot.is_none()
        }

        #[cfg(not(unix))]
        {
            true
        }
    }

    /// Kills the child and every process descended from it.
    ///
    /// The child is still killed when sweeping the surrounding subtree fails. A direct child-kill
    /// failure takes precedence over the sweep failure after both cleanup attempts complete.
    // #[gamma::skip(fn_value.ok, reason = "Returning without killing leaves native descendants and output readers alive; the observed mutant times out instead of producing a completed test verdict.", tag = "timeout")]
    fn kill(&self, child: &mut Child) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            let pid = child.id();
            kill_with_observation(
                || group::exited(pid),
                |leader_exited| self.sweep(leader_exited),
                || kill_if_running(child),
            )
        }

        // The group or job may not have covered the child — the id could not be converted, the job
        // could not be created — and in any case this is what makes `wait` return.
        #[cfg(not(target_os = "macos"))]
        kill_with(
            child,
            || {
                self.sweep(
                    // #[gamma::skip(literal.bool_flip, reason = "This call forwards the running-leader state into native containment. Windows jobs ignore the flag; exercising the Unix kill adapter at this exact call requires a real child, which deterministic unit tests cannot spawn.", tag = "native-boundary")]
                    false,
                )
            },
            kill_if_running,
        )
    }

    /// Ends the subtree and reaps its leader without exposing its group id to reuse.
    ///
    /// Returns the leader's exit status when this call reaps it. On macOS, a repeated call after
    /// proven cleanup succeeds with `None` because the leader's status has already been consumed.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::Other`] when the leader has already been reaped, except for a
    /// repeated macOS call after proven cleanup. An external reap leaves cleanup unproven and
    /// still returns an error. Other errors report the operating system's reason when cleanup or
    /// reaping fails. A reap failure takes precedence when both operations fail.
    /// On macOS, a memory sampler failure is reported after successful cleanup and reaping,
    /// preserving its error kind without marking cleanup as unproven.
    pub fn terminate(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(target_os = "macos")]
        let sampled = self.sampler.as_mut().map_or(Ok(()), |sampler| sampler.finish(true));

        let Some(mut child) = self.child.take() else {
            #[cfg(target_os = "macos")]
            if !self.output_cleanup_unproven {
                return Ok(None);
            }

            return Err(io::Error::other("the subtree leader was already reaped"));
        };

        let killed = self.kill(&mut child);
        #[cfg(target_os = "macos")]
        if killed.as_ref().is_err_and(group::is_no_child_to_wait_for) {
            self.output_cleanup_unproven = true;
            let revoked = self.revoke_group();
            drop(child);
            return Err(with_cleanup_failure(
                killed.expect_err("the preceding ECHILD guard established that cleanup failed"),
                revoked,
            ));
        }
        #[cfg(target_os = "macos")]
        let reaped = self.finish_sampled_termination(killed, sampled, || child.wait())?;
        #[cfg(not(target_os = "macos"))]
        let reaped = self.finish_termination(killed, || child.wait())?;

        Ok(Some(reaped))
    }

    /// Reports accounting failure only after termination has proved cleanup and reaped the leader.
    #[cfg(target_os = "macos")]
    fn finish_sampled_termination<T>(
        &mut self,
        killed: io::Result<()>,
        sampled: io::Result<()>,
        reap: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let reaped = self.finish_termination(killed, reap)?;
        sampled.map_err(|cause| sampler_failure(&cause))?;
        Ok(reaped)
    }

    /// Releases the watch before reaping and records whether termination proved cleanup.
    fn finish_termination<T>(&mut self, killed: io::Result<()>, reap: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let mut proven = killed.is_ok();
        let reaped = terminate_leader_with(
            self,
            |subtree| {
                // #[gamma::skip(stmt.delete_call, reason = "release has no effect on non-Unix mutation hosts; Unix tests assert termination frees the watched slot before reaping")]
                subtree.release();
                killed
            },
            |_subtree| {
                let reaped = reap();
                proven &= reaped.is_ok();
                reaped
            },
        );
        if !proven {
            self.output_cleanup_unproven = true;
        }
        reaped
    }

    /// Ends descendants while their leader's process-group id is still reserved.
    ///
    /// An exited leader can leave servers and inherited pipe handles behind. This private
    /// primitive is reachable only from [`Self::observe`] and [`Self::terminate`], which signal
    /// before reaping that leader, so `killpg` cannot name a replacement group.
    #[cfg_attr(
        not(unix),
        expect(unused_variables, reason = "only Unix process groups use the leader's observed exit")
    )]
    // #[gamma::skip(parameter.default_shadow, reason = "The sole sweep argument selects native Unix group signalling and is unused by Windows jobs. The exact native adapter requires operating-system process state; scripted policy tests cannot distinguish this argument on the Windows mutation host.", tag = "native-boundary")]
    fn sweep(&self, leader_exited: bool) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        if self.sampler.as_ref().is_some_and(Sampler::swept) {
            // A successful sampler sweep already signalled every member. Repeating it can
            // encounter only zombies, which macOS reports as EPERM, obscuring the breach.
            return Ok(());
        }

        #[cfg(any(test, feature = "fault-injection"))]
        if faults::fired(faults::Fault::Sweep) {
            return Err(io::Error::other("subtree sweep failed as requested by a test"));
        }

        // The cgroup reaches further than the process group does: a descendant that called
        // `setsid` has left the group without changing its cgroup membership, so this goes first where it
        // exists.
        #[cfg(target_os = "linux")]
        let boundary_killed = self.cgroup.as_ref().map_or(Ok(()), Cgroup::kill);

        // Signalling the group has to come first: killing the leader on its own leaves the group
        // without one, and the descendants are then reparented and unreachable.
        #[cfg(target_os = "linux")]
        let killed = match (self.cgroup.is_none(), self.group) {
            (true, Some(group)) => crate::linux_descendants::sweep(group, || sweep_group(Some(group), leader_exited)),
            _ => sweep_group(self.group, leader_exited),
        };

        #[cfg(all(unix, not(target_os = "linux")))]
        let killed = sweep_group(self.group, leader_exited);

        #[cfg(windows)]
        let boundary_killed = self.job.as_ref().map_or(Ok(()), Job::terminate);

        #[cfg(target_os = "linux")]
        return boundary_killed.and(killed);

        #[cfg(all(unix, not(target_os = "linux")))]
        return killed;

        #[cfg(windows)]
        return boundary_killed;

        #[cfg(not(any(unix, windows)))]
        Ok(())
    }

    #[cfg(all(test, unix))]
    fn id(&self) -> u32 {
        self.child.as_ref().expect("the subtree leader is live").id()
    }

    #[cfg(all(test, windows))]
    const fn child(&self) -> &Child {
        self.child.as_ref().expect("the subtree leader is live")
    }
}

struct OutputReader {
    thread: JoinHandle<io::Result<()>>,
    bytes: Arc<Mutex<Vec<u8>>>,
    retaining: Arc<AtomicBool>,
}

const STDOUT_READER_THREAD: &str = "cargo-gamma-process-stdout";
const STDERR_READER_THREAD: &str = "cargo-gamma-process-stderr";
const STDOUT_STREAM: &str = "stdout";
const STDERR_STREAM: &str = "stderr";
/// Allows large workspace metadata/listings without allowing unbounded repository-controlled output.
const STDOUT_CAPTURE_LIMIT: usize = 64 * 1024 * 1024;
/// Keeps the most recent setup failure diagnostics without retaining a verbose helper's history.
const STDERR_CAPTURE_LIMIT: usize = 64 * 1024;
/// Amortizes reads and capture locking while bounding each reader's stack buffer to 8 KiB.
const OUTPUT_READ_CHUNK_SIZE: usize = 8192;
/// Trades exit-observation latency for less busy polling by pausing between checks.
const OUTPUT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(1);

#[cfg(test)]
fn output_reader<R>(pipe: Option<R>, name: &'static str) -> io::Result<Option<OutputReader>>
where
    R: io::Read + Send + 'static,
{
    output_reader_bounded(pipe, name, STDOUT_CAPTURE_LIMIT, false)
}

fn output_reader_bounded<R>(pipe: Option<R>, name: &'static str, limit: usize, tail: bool) -> io::Result<Option<OutputReader>>
where
    R: io::Read + Send + 'static,
{
    output_reader_with_spawn(pipe, |pipe, captured, capture_enabled| {
        thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || read_output(pipe, &captured, &capture_enabled, limit, tail))
    })
}

fn output_reader_with_spawn<R>(
    pipe: Option<R>,
    spawn: impl FnOnce(R, Arc<Mutex<Vec<u8>>>, Arc<AtomicBool>) -> io::Result<JoinHandle<io::Result<()>>>,
) -> io::Result<Option<OutputReader>>
where
    R: io::Read + Send + 'static,
{
    pipe.map(|pipe| {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let retaining = Arc::new(AtomicBool::new(true));
        let captured = Arc::clone(&bytes);
        let capture_enabled = Arc::clone(&retaining);
        let thread = spawn(pipe, captured, capture_enabled)?;

        Ok(OutputReader { thread, bytes, retaining })
    })
    .transpose()
}

/// Retains a bounded prefix or tail while draining to EOF, even when retention is disabled.
///
/// The limit bounds retained bytes, not reading. Overflow detection and caller-side cleanup
/// remain separate responsibilities.
fn read_output<R>(mut pipe: R, captured: &Mutex<Vec<u8>>, capture_enabled: &AtomicBool, limit: usize, tail: bool) -> io::Result<()>
where
    R: io::Read,
{
    // The initialization value is not observed: `Read` initializes the reported prefix,
    // and the unreported suffix is never copied into the capture.
    // #[gamma::skip(literal.int_increment, reason = "the reader overwrites every byte in the reported prefix and the untouched suffix is never observed")]
    let mut chunk = [0_u8; OUTPUT_READ_CHUNK_SIZE];

    loop {
        let read = match pipe.read(&mut chunk) {
            Ok(read) => read,
            // #[gamma::skip(match_guard.always_true, tag = "timeout", reason = "Retrying every read error instead of only Interrupted repeatedly retries terminal pipe failures indefinitely.")]
            Err(cause) if cause.kind() == io::ErrorKind::Interrupted => continue,
            Err(cause) => return Err(cause),
        };
        // #[gamma::skip(cond.always_false, literal.int_increment, tag = "timeout", reason = "Removing the zero-byte EOF exit or changing it to one keeps reading an exhausted pipe forever.")]
        if read == 0 {
            return Ok(());
        }

        let mut captured = captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if capture_enabled.load(Ordering::Acquire) {
            // One sentinel byte records overflow without retaining the rest of the stream.
            let capacity = limit.saturating_add(1);
            if tail {
                let keep = read.min(capacity);
                let discard = captured.len().saturating_add(keep).saturating_sub(capacity);
                captured.drain(..discard);
                captured.extend_from_slice(&chunk[read - keep..read]);
            } else {
                let keep = read.min(capacity.saturating_sub(captured.len()));
                captured.extend_from_slice(&chunk[..keep]);
            }
        }
    }
}

fn discard_output_reader(reader: Option<&OutputReader>) {
    if let Some(reader) = reader {
        reader.retaining.store(false, Ordering::Release);
        let mut bytes = reader.bytes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        bytes.clear();
        // #[gamma::skip(stmt.delete_call, reason = "releasing a potentially large capture allocation is a performance and memory-retention requirement")]
        bytes.shrink_to_fit();
    }
}

fn discard_output_before_error(error: io::Error, stdout: Option<&OutputReader>, stderr: Option<&OutputReader>) -> io::Error {
    discard_output_reader(stdout);
    discard_output_reader(stderr);
    error
}

fn join_output_reader(reader: Option<OutputReader>, stream: &str) -> io::Result<Vec<u8>> {
    match reader {
        Some(reader) => {
            reader
                .thread
                .join()
                .map_err(|_panic| io::Error::other(format!("the {stream} reader thread panicked")))??;
            Ok(Arc::try_unwrap(reader.bytes)
                .expect("the reader thread is joined, so it released the only other capture reference")
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner))
        }
        None => Ok(Vec::new()),
    }
}

fn wait_for_output(subtree: &mut ProcessTree) -> io::Result<ExitStatus> {
    loop {
        #[cfg(any(test, feature = "fault-injection"))]
        if faults::fired(faults::Fault::OutputWait) {
            return Err(io::Error::other("output wait failed as requested by a test"));
        }

        if let Some(status) = subtree.observe()? {
            return Ok(status);
        }

        // #[gamma::skip(all, tag = "non-contract", reason = "The output-wait sleep throttles polling only; removing it changes CPU usage but not captured bytes or termination status.")]
        thread::sleep(OUTPUT_WAIT_POLL_INTERVAL);
    }
}

/// Maps one accounting reading into the shape callers see, or reports no accounting at all.
///
/// Split out of `usage` so the mapping — trivial once a reading exists — has a decision to test
/// against an injected reading, since a `Cgroup` that has actually measured something can only be
/// produced by a real, kernel-delegated cgroup this host does not always have.
#[cfg(target_os = "linux")]
fn usage_from_reading(reading: Option<(Option<u64>, bool)>) -> MemoryUsage {
    reading.map_or_else(MemoryUsage::default, |(peak, exhausted)| MemoryUsage { peak, exhausted })
}

/// Converts a freshly spawned child's process id into the group id `adopt` watches it under.
///
/// Pulled out of `adopt` so the failure — which cannot happen on a real Linux host, since no pid
/// ever approaches `i32::MAX` — has a decision to test on its own, without needing a process whose
/// id actually overflows a signal's idea of one.
#[cfg(unix)]
fn group_id(child_id: u32) -> Result<i32, PlatformError> {
    i32::try_from(child_id).map_err(|_out_of_range| {
        PlatformError::new_static(
            Situation::Refused,
            "the child's process id does not fit a process group id, so it could not be watched for interrupts",
        )
    })
}

/// Preserves a containment refusal while reporting failure to clean up its child.
fn abandoning(refusal: PlatformError, child: &mut Child, guard: &SpawnGuard) -> PlatformError {
    let cleanup = abandon(child, guard);
    #[cfg(any(test, feature = "fault-injection"))]
    // #[gamma::skip(cond.always_true, reason = "This override is test-only fault-injection plumbing, not production abandonment policy.", tag = "non-contract")]
    let cleanup = if faults::fired(faults::Fault::AbandonCleanup) {
        Err(io::Error::other("abandonment cleanup failed as requested by a test"))
    } else {
        cleanup
    };

    match cleanup {
        Ok(()) => refusal,
        Err(cause) => PlatformError::because(
            Situation::Refused,
            format!("{refusal}; cleanup of the refused child also failed"),
            cause,
        ),
    }
}

/// Ends a child that failed containment before it can escape its unregistered subtree.
#[cfg_attr(
    not(any(target_os = "linux", windows)),
    expect(
        unused_variables,
        reason = "only Linux cgroups and Windows jobs carry containment state needed during abandonment"
    )
)]
fn abandon(child: &mut Child, guard: &SpawnGuard) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let boundary_killed = guard.cgroup.as_ref().map_or(Ok(()), Cgroup::kill);

    #[cfg(unix)]
    let group_killed = i32::try_from(child.id()).map_or(Ok(()), group::kill);

    #[cfg(windows)]
    let boundary_killed = guard.job.as_ref().map_or(Ok(()), Job::terminate);

    let child_killed = kill_if_running(child);
    let reaped = child.wait().map(|_status| ());

    #[cfg(target_os = "linux")]
    {
        reaped.and(child_killed).and(boundary_killed).and(group_killed)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        reaped.and(child_killed).and(group_killed)
    }

    #[cfg(windows)]
    {
        reaped.and(child_killed).and(boundary_killed)
    }

    #[cfg(not(any(unix, windows)))]
    {
        reaped.and(child_killed)
    }
}

/// Starts requested sampling while the spawn guard still protects a failed adoption's cleanup.
#[cfg(target_os = "macos")]
fn start_sampler(child: &mut Child, guard: &SpawnGuard, group: i32, slot: usize) -> Result<Option<Sampler>, PlatformError> {
    if !guard.memory.wanted() {
        return Ok(None);
    }
    let pid = child.id();
    Sampler::start(group, guard.memory, move || {
        kill_with_observation(|| group::exited(pid), |exited| sweep_group(Some(group), exited), || Ok(()))
    })
    .map(Some)
    .map_err(|refusal| {
        // No worker exists on failure. Revoke the watch before abandonment can reap the leader;
        // the spawn window is still held, so an interrupt cannot leave this child behind.
        interrupt::forget(slot, group);
        abandoning(refusal, child, guard)
    })
}

/// Signals the retained group using the existing exited-leader handling.
///
/// On macOS, this first stops and ends every descendant found through its parent, which killing
/// the group alone would leave running.
#[cfg(unix)]
fn sweep_group(group: Option<i32>, leader_exited: bool) -> io::Result<()> {
    group.map_or(Ok(()), |group| {
        let kill = || {
            if leader_exited {
                group::kill_after_exit(group)
            } else {
                group::kill(group)
            }
        };

        #[cfg(target_os = "macos")]
        {
            descendants::sweep(group, kill)
        }

        #[cfg(not(target_os = "macos"))]
        {
            kill()
        }
    })
}

/// Selects the macOS group sweep while the leader remains unreaped.
///
/// A pending first observation can race with the leader's exit before `killpg`. When that sweep
/// reports `EPERM`, briefly re-observe a bounded number of times and retry the exited-leader path
/// only if an observation proves the exit. An `ECHILD` means another waiter released the numeric
/// identifier, so no further signal is sent through it. The caller must be the sole waiter during this sequence;
/// a concurrent external reap could free the identifier after observation and before the sweep.
#[cfg(target_os = "macos")]
fn kill_with_observation(
    observe_exit: impl FnMut() -> io::Result<bool>,
    sweep: impl FnMut(bool) -> io::Result<()>,
    kill_child: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    kill_with_observation_and_pause(observe_exit, sweep, kill_child, || thread::sleep(EXIT_OBSERVATION_PAUSE))
}

// An exiting leader can disappear from killpg before waitid reports its exit.
// Allow that brief transition to settle, with at most about 50 ms of pauses.
#[cfg(target_os = "macos")]
const EXIT_OBSERVATION_ATTEMPTS: usize = 50;
#[cfg(target_os = "macos")]
const EXIT_OBSERVATION_PAUSE: Duration = Duration::from_millis(1);

#[cfg(target_os = "macos")]
fn kill_with_observation_and_pause(
    mut observe_exit: impl FnMut() -> io::Result<bool>,
    mut sweep: impl FnMut(bool) -> io::Result<()>,
    kill_child: impl FnOnce() -> io::Result<()>,
    mut pause: impl FnMut(),
) -> io::Result<()> {
    let swept = match observe_exit() {
        Ok(leader_exited) => {
            let first = sweep(leader_exited);
            if !leader_exited && first.as_ref().is_err_and(|cause| cause.raw_os_error() == Some(libc::EPERM)) {
                let mut retry = first;
                for _ in 0..EXIT_OBSERVATION_ATTEMPTS {
                    pause();
                    match observe_exit() {
                        Ok(true) => {
                            retry = sweep(true);
                            break;
                        }
                        Err(cause) if group::is_no_child_to_wait_for(&cause) => {
                            retry = Err(cause);
                            break;
                        }
                        Err(_) => break,
                        Ok(false) => {}
                    }
                }
                retry
            } else {
                first
            }
        }
        Err(cause) if group::is_no_child_to_wait_for(&cause) => Err(cause),
        Err(cause) => {
            // The unreaped leader still reserves the group identifier. A failed observation does
            // not prove the group is gone, so descendants still need a best-effort running sweep.
            let _group_sweep = sweep(false);
            Err(cause)
        }
    };

    if swept.as_ref().is_err_and(group::is_no_child_to_wait_for) {
        return swept;
    }

    // A group sweep can fail while direct child termination remains possible, and an uncontained
    // child still needs this fallback. A direct kill failure takes precedence over the sweep error.
    kill_child().and(swept)
}

/// Kills a child unless the failed kill proves to have raced with its exit.
fn kill_if_running(child: &mut Child) -> io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    let killed = if faults::fired(faults::Fault::Kill) {
        Err(io::Error::other("child kill failed as requested by a test"))
    } else {
        child.kill()
    };
    #[cfg(not(any(test, feature = "fault-injection")))]
    let killed = child.kill();

    match killed {
        Ok(()) => Ok(()),
        Err(kill_error) => resolve_kill_failure(kill_error, &child.try_wait()),
    }
}

#[cfg(any(test, not(target_os = "macos")))]
// #[gamma::skip(fn_value.ok, reason = "The no-op mutant leaves native descendants and their readers running and timed out in the exhaustive campaign; callback-level cleanup mutations remain enabled.", tag = "timeout")]
fn kill_with<C>(child: &mut C, sweep: impl FnOnce() -> io::Result<()>, kill: impl FnOnce(&mut C) -> io::Result<()>) -> io::Result<()> {
    let swept = sweep();
    let killed = kill(child);
    killed.and(swept)
}

fn terminate_leader_with<C, T>(
    child: &mut C,
    cleanup: impl FnOnce(&mut C) -> io::Result<()>,
    wait: impl FnOnce(&mut C) -> io::Result<T>,
) -> io::Result<T> {
    let killed = cleanup(child);
    let reaped = reaped_after_cleanup(wait(child), killed)?;

    #[cfg(any(test, feature = "fault-injection"))]
    if faults::fired(faults::Fault::Terminate) {
        return Err(io::Error::other("subtree termination failed as requested by a test"));
    }

    Ok(reaped)
}

/// Names the memory sampler as the source of an accounting failure, preserving its error kind.
#[cfg(target_os = "macos")]
fn sampler_failure(cause: &io::Error) -> io::Error {
    io::Error::new(cause.kind(), format!("the memory sampler failed: {cause}"))
}

fn reaped_after_cleanup<T>(reaped: io::Result<T>, killed: io::Result<()>) -> io::Result<T> {
    let reaped = reaped?;
    killed?;
    Ok(reaped)
}

fn resolve_kill_failure(kill_error: io::Error, status: &io::Result<Option<ExitStatus>>) -> io::Result<()> {
    match status {
        Ok(Some(_status)) => Ok(()),
        Ok(None) | Err(_) => Err(kill_error),
    }
}

/// Performs the only safe order after an exit observation.
///
/// Kept separate so the regression can run the exact order against a fake process-group backend
/// that reuses the group's numeric identifier as soon as its leader is reaped.
#[cfg(any(unix, test))]
enum Observation<T> {
    Pending,
    Reaped(T),
    CleanupFailed(io::Error),
    ReapFailed(io::Error),
}

#[cfg(unix)]
fn with_cleanup_failure(primary: io::Error, cleanup: io::Result<()>) -> io::Error {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup) => io::Error::new(
            primary.kind(),
            format!("{primary}; cleanup after the leader was reaped also failed: {cleanup}"),
        ),
    }
}

#[cfg(any(unix, test))]
fn cleanup_after_observation<T>(
    observed: bool,
    cleanup: impl FnOnce() -> io::Result<()>,
    reap: impl FnOnce() -> io::Result<T>,
) -> Observation<T> {
    if !observed {
        return Observation::Pending;
    }

    let cleaned = cleanup();
    let reaped = reap();

    match (cleaned, reaped) {
        (Ok(()), Ok(status)) => Observation::Reaped(status),
        (Err(cause), Ok(_status)) => Observation::CleanupFailed(cause),
        (Ok(()), Err(cause)) => Observation::ReapFailed(cause),
        (Err(_cleanup), Err(reap)) => Observation::ReapFailed(reap),
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(sampler) = self.sampler.as_mut() {
            let _stopped = sampler.finish(false);
        }
        let mut child = self.child.take();

        if let Some(child) = child.as_mut() {
            let _killed = self.kill(child);
        }

        // #[gamma::skip(stmt.delete_call, reason = "release is a no-op on non-Unix mutation hosts; Unix tests assert both empty and live drops free the exact watched slot")]
        self.release();

        if let Some(mut child) = child {
            let _reaped = child.wait();
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::cell::{Cell, RefCell};
    #[cfg(unix)]
    use core::mem;
    #[cfg(unix)]
    use std::env;
    use std::error::Error as _;
    use std::fs;
    #[cfg(unix)]
    use std::io::{BufRead as _, Write as _};
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;
    use std::sync::PoisonError;
    use std::time::Instant;

    use camino::Utf8Path;
    use ohno::ErrorExt as _;

    use super::*;
    use crate::testing;

    thread_local! {
        pub(super) static BACKOFF_FAILURE: core::cell::RefCell<Option<PlatformError>> = const { core::cell::RefCell::new(None) };
    }

    #[test]
    #[cfg(windows)]
    fn survivor_prepared_backoff_propagates_native_interrupt_refusals_without_spawning() {
        struct Restore(Option<PlatformError>);
        impl Drop for Restore {
            fn drop(&mut self) {
                BACKOFF_FAILURE.with_borrow_mut(|failure| *failure = self.0.take());
            }
        }
        let _restore = Restore(BACKOFF_FAILURE.replace(Some(PlatformError::new_static(
            Situation::Interrupted,
            "native interrupt-window reopen probe",
        ))));
        let prepared = PreparedCommand {
            command: Command::new("never-spawned-backoff-probe"),
            guard: SpawnGuard::default(),
        };
        let error = prepared.backoff(Duration::ZERO).unwrap_err();
        assert_eq!(error.situation(), Situation::Interrupted);
        assert!(error.to_string().contains("native interrupt-window reopen probe"));
        assert!(BACKOFF_FAILURE.with_borrow(Option::is_none));
    }

    struct PausedReader {
        reads: usize,
        ready: std::sync::mpsc::SyncSender<()>,
        resume: std::sync::mpsc::Receiver<()>,
    }

    impl io::Read for PausedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            match self.reads {
                1 => {
                    buf.fill(b'x');
                    self.ready.send(()).expect("the watchdog is waiting for captured output");
                    Ok(buf.len())
                }
                2 => {
                    self.resume.recv().expect("the watchdog releases the inherited-pipe stand-in");
                    buf.fill(b'y');
                    Ok(buf.len())
                }
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn nov7_output_reader_returns_thread_creation_errors() {
        let mut spawns = 0;
        let result = output_reader_with_spawn(Some(io::Cursor::new(Vec::<u8>::new())), |_, _, _| {
            spawns += 1;
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "scripted thread-spawn refusal"))
        });
        assert_eq!(spawns, 1);
        let Err(error) = result else {
            panic!("expected the injected thread-spawn refusal");
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "scripted thread-spawn refusal");
    }

    #[test]
    fn concurrent_readers_bound_retained_bytes_before_output_is_assembled() {
        let readers = (0..4)
            .flat_map(|_| {
                [false, true].map(|tail| {
                    let mut text = vec![b'x'; OUTPUT_READ_CHUNK_SIZE * 3];
                    text.extend_from_slice(b"diagnostic-tail");
                    let reader = output_reader_bounded(Some(io::Cursor::new(text)), "bounded-reader", 64, tail)
                        .expect("reader starts")
                        .expect("present pipe");
                    (reader, tail)
                })
            })
            .collect::<Vec<_>>();
        for (reader, tail) in readers {
            let bytes = join_output_reader(Some(reader), "bounded-reader").expect("complete read");
            assert_eq!(bytes.len(), 65, "the reader retains only the bound plus an overflow sentinel");
            if tail {
                assert!(bytes.ends_with(b"diagnostic-tail"));
            } else {
                assert!(bytes.iter().all(|byte| *byte == b'x'));
            }
        }
    }

    #[test]
    fn zero_byte_capture_limits_retain_only_the_overflow_sentinel() {
        for tail in [false, true] {
            let reader = output_reader_bounded(Some(io::Cursor::new(b"abc")), "zero-bound", 0, tail).unwrap();
            assert_eq!(join_output_reader(reader, "zero-bound").unwrap(), if tail { b"c" } else { b"a" });
        }
    }

    #[test]
    fn detached_output_capture_releases_bytes_and_stops_retaining() {
        let (ready, started) = std::sync::mpsc::sync_channel(0);
        let (resume, continue_reading) = std::sync::mpsc::sync_channel(0);
        let reader = output_reader(
            Some(PausedReader {
                reads: 0,
                ready,
                resume: continue_reading,
            }),
            "bounded-output-capture",
        )
        .expect("the output reader starts")
        .expect("the stand-in pipe is present");

        started
            .recv_timeout(Duration::from_secs(1))
            .expect("the watchdog observes the first captured chunk");
        discard_output_reader(Some(&reader));
        {
            let bytes = reader.bytes.lock().unwrap_or_else(PoisonError::into_inner);
            assert!(bytes.is_empty(), "detachment retained bytes already captured");
            assert_eq!(bytes.capacity(), 0, "detachment retained the capture allocation");
        }

        resume.send(()).expect("the blocked reader is released");
        assert!(
            join_output_reader(Some(reader), "stand-in")
                .expect("the reader finishes")
                .is_empty(),
            "capture resumed after detachment"
        );
    }

    #[test]
    fn error_cleanup_discards_every_started_output_reader() {
        let bytes = Arc::new(Mutex::new(vec![1_u8, 2, 3]));
        let retaining = Arc::new(AtomicBool::new(true));
        let reader = OutputReader {
            thread: thread::spawn(|| Ok(())),
            bytes: Arc::clone(&bytes),
            retaining: Arc::clone(&retaining),
        };

        let error = discard_output_before_error(io::Error::other("cleanup failed"), Some(&reader), None);

        assert_eq!(error.to_string(), "cleanup failed");
        assert!(!retaining.load(Ordering::Acquire));
        assert!(bytes.lock().unwrap_or_else(PoisonError::into_inner).is_empty());
        reader.thread.join().expect("reader thread").expect("reader result");
    }

    struct FailingReader;

    impl io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "injected read failure"))
        }
    }

    struct InterruptedReader(u8);

    impl io::Read for InterruptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0 {
                0 => {
                    self.0 = 1;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "injected interruption"));
                }
                1 => self.0 = 2,
                _ => return Ok(0),
            }

            let text = b"complete";
            buf[..text.len()].copy_from_slice(text);
            Ok(text.len())
        }
    }

    #[test]
    fn output_reader_preserves_absence_and_read_failures() {
        let absent = output_reader::<io::Empty>(None, "absent-output").expect("absence needs no thread");
        discard_output_reader(absent.as_ref());
        assert_eq!(join_output_reader(absent, "absent").expect("absence is empty"), Vec::<u8>::new());

        let failed = output_reader(Some(FailingReader), "failing-output")
            .expect("the failing reader thread starts")
            .expect("the stand-in pipe is present");
        let error = join_output_reader(Some(failed), "failing").expect_err("the injected read failure is preserved");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn output_reader_retries_interrupted_reads() {
        let reader = output_reader(Some(InterruptedReader(0)), "interrupted-output")
            .expect("the interrupted reader thread starts")
            .expect("the stand-in pipe is present");

        assert_eq!(
            join_output_reader(Some(reader), "interrupted").expect("the reader retries"),
            b"complete"
        );
    }

    struct ScriptedReader<I>(I);

    impl<I: Iterator<Item = io::Result<Vec<u8>>>> io::Read for ScriptedReader<I> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = self.0.next().expect("EOF and hard failures must terminate before another read")?;
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    #[test]
    fn output_reader_stops_at_eof_and_propagates_hard_failures_without_retrying() {
        let captured = Mutex::new(Vec::new());
        let retaining = AtomicBool::new(true);
        let reader = ScriptedReader(vec![Err(io::Error::from(io::ErrorKind::Interrupted)), Ok(vec![b'x']), Ok(Vec::new())].into_iter());
        read_output(reader, &captured, &retaining, 4, false).unwrap();
        assert_eq!(*captured.lock().unwrap(), b"x");
        let reader = ScriptedReader(vec![Err(io::Error::new(io::ErrorKind::BrokenPipe, "hard failure"))].into_iter());
        let cause = read_output(reader, &captured, &retaining, 4, false).unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(cause.to_string(), "hard failure");
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn capture_diagnostics_bound_valid_and_invalid_utf8_without_changing_recoverable_bytes() {
        struct RefusingWriter;
        impl fmt::Write for RefusingWriter {
            fn write_str(&mut self, _: &str) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        crate::unwind_contracts::assert_unwind_safe::<CapturedOutput>();
        for byte in [b'x', 0xff] {
            let stdout = vec![byte; 128 * 1024];
            let mut stderr = vec![byte; 16 * 1024];
            stderr.extend_from_slice(b"diagnostic-tail");
            let overflow = CaptureLimitExceeded::new(CapturedOutput(Output {
                status: ExitStatus::from_raw(0),
                stdout: stdout.clone(),
                stderr: stderr.clone(),
            }));
            assert!(format!("{:?}", overflow.output).len() < 256);
            let debug = format!("{overflow:?}");
            assert!(debug.contains("stdout_bytes: 131072"), "{debug}");
            assert!(debug.contains("stderr_bytes: 16399"), "{debug}");
            assert!(fmt::write(&mut RefusingWriter, format_args!("{}", overflow.output)).is_err());
            let diagnostic = overflow.message();
            assert!(diagnostic.len() < 4096);
            assert!(diagnostic.contains("child output exceeded its capture limit"), "{diagnostic}");
            assert!(diagnostic.contains("[earlier stderr omitted]"), "{diagnostic}");
            assert!(diagnostic.ends_with("diagnostic-tail"), "{diagnostic}");
            if byte == 0xff {
                assert!(diagnostic.contains(char::REPLACEMENT_CHARACTER), "{diagnostic}");
            }
            let failure = OutputError::from(io::Error::other(overflow));
            let captured = failure.captured_output().unwrap();
            assert!(captured.status.success());
            assert_eq!(captured.stdout, stdout);
            assert_eq!(captured.stderr, stderr);
        }
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn capture_diagnostics_retain_exactly_the_last_kibibyte_at_the_preview_boundary() {
        let mut stderr = vec![b'x'; 1025];
        stderr[0] = b'!';
        let output = CapturedOutput(Output {
            status: ExitStatus::from_raw(0),
            stdout: Vec::new(),
            stderr,
        });
        let diagnostic = output.to_string();
        let (_, tail) = diagnostic.split_once("stderr tail:\n").unwrap();
        assert_eq!(tail, format!("[earlier stderr omitted]\n{}", "x".repeat(1024)));
    }

    #[test]
    fn capture_recovery_does_not_replace_other_error_causes() {
        for failure in [
            OutputError::from(io::Error::from(io::ErrorKind::NotFound)),
            OutputError::from(io::Error::other("foreign I/O failure")),
            OutputError::from(PlatformError::new_static(Situation::Refused, "native containment failure")),
        ] {
            let original = failure.source().unwrap().to_string();
            assert!(failure.captured_output().is_none());
            assert_eq!(failure.to_string(), original);
        }
    }

    #[test]
    #[cfg(not(miri))]
    fn generated_read_partitions_preserve_bounded_capture_and_drain_to_eof() {
        bolero::check!()
            .with_type::<([u8; 256], [u8; 32], u16, u16)>()
            .for_each(|(bytes, partitions, length, limit)| {
                let mut remaining = &bytes[..usize::from(*length) % (bytes.len() + 1)];
                let mut script = Vec::new();
                for partition in partitions.iter().cycle() {
                    if remaining.is_empty() {
                        break;
                    }
                    let count = (usize::from(*partition) + 1).min(remaining.len());
                    script.push(remaining[..count].to_vec());
                    remaining = &remaining[count..];
                }
                let complete = script.concat();
                let limit = usize::from(*limit) % (complete.len() + 2);
                for tail in [false, true] {
                    let reads = script.iter().cloned().map(Ok).chain(core::iter::once(Ok(Vec::new())));
                    let mut reader = ScriptedReader(reads);
                    let captured = Mutex::new(Vec::new());
                    read_output(&mut reader, &captured, &AtomicBool::new(true), limit, tail).unwrap();
                    let captured = captured.into_inner().unwrap();
                    let count = complete.len().min(limit + 1);
                    let expected = if tail {
                        &complete[complete.len() - count..]
                    } else {
                        &complete[..count]
                    };
                    assert_eq!(captured, expected);
                    assert_eq!(captured.len() > limit, complete.len() > limit);
                    assert!(reader.0.next().is_none(), "every scripted read, including EOF, must be consumed");
                }
            });
    }

    #[test]
    fn captured_streams_keep_distinct_thread_and_error_names() {
        assert!(STDOUT_READER_THREAD.starts_with("cargo-gamma-process-"));
        assert!(STDERR_READER_THREAD.starts_with("cargo-gamma-process-"));
        assert_ne!(STDOUT_READER_THREAD, STDERR_READER_THREAD);
        assert_ne!(STDOUT_STREAM, STDERR_STREAM);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn terminating_an_already_reaped_subtree_reports_the_exact_reason() {
        let mut subtree = ProcessTree {
            child: None,
            output_cleanup_unproven: false,
            #[cfg(unix)]
            group: None,
            #[cfg(unix)]
            slot: None,
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            metered: false,
        };

        let reason = subtree.terminate().expect_err("an absent leader was already reaped");

        assert_eq!(reason.to_string(), "the subtree leader was already reaped");
        assert!(subtree.take_stdout().is_none(), "no leader means no stdout pipe");
        assert!(subtree.take_stderr().is_none(), "no leader means no stderr pipe");
    }

    #[test]
    fn error_cleanup_discards_both_independent_capture_buffers() {
        let make_reader = || OutputReader {
            thread: thread::spawn(|| Ok(())),
            bytes: Arc::new(Mutex::new(vec![1, 2, 3])),
            retaining: Arc::new(AtomicBool::new(true)),
        };
        let stdout = make_reader();
        let stderr = make_reader();
        let error = discard_output_before_error(io::Error::other("primary"), Some(&stdout), Some(&stderr));
        assert_eq!(error.to_string(), "primary");
        for reader in [stdout, stderr] {
            assert!(!reader.retaining.load(Ordering::Acquire));
            assert!(reader.bytes.lock().unwrap_or_else(PoisonError::into_inner).is_empty());
            reader.thread.join().expect("reader terminates").expect("reader completes");
        }
    }

    #[test]
    fn reader_thread_panics_return_stream_context_instead_of_panicking() {
        let reader = OutputReader {
            thread: thread::spawn(|| panic!("injected capture thread panic")),
            bytes: Arc::new(Mutex::new(Vec::new())),
            retaining: Arc::new(AtomicBool::new(true)),
        };
        let error = join_output_reader(Some(reader), "campaign-stream").expect_err("a reader panic is an I/O error");
        assert_eq!(error.to_string(), "the campaign-stream reader thread panicked");
    }

    #[test]
    fn termination_requires_successful_sweep_and_reap_to_prove_cleanup() {
        for (kill_ok, reap_ok, cleanup_failed, expected_error) in [
            (true, true, false, None),
            (false, true, true, Some("group kill failed")),
            (true, false, true, Some("leader reap failed")),
            (false, false, true, Some("leader reap failed")),
        ] {
            for already_unproven in [false, true] {
                let mut subtree = ProcessTree {
                    #[cfg(target_os = "macos")]
                    sampler: None,
                    child: None,
                    output_cleanup_unproven: already_unproven,
                    #[cfg(unix)]
                    group: None,
                    #[cfg(unix)]
                    slot: None,
                    #[cfg(target_os = "linux")]
                    cgroup: None,
                    #[cfg(target_os = "linux")]
                    metered: false,
                    #[cfg(windows)]
                    job: None,
                    #[cfg(windows)]
                    metered: false,
                };
                let calls = Cell::new(0);
                let killed = if kill_ok {
                    Ok(())
                } else {
                    Err(io::Error::other("group kill failed"))
                };
                let result = subtree.finish_termination(killed, || {
                    calls.set(calls.get() + 1);
                    if reap_ok {
                        Ok(42)
                    } else {
                        Err(io::Error::other("leader reap failed"))
                    }
                });
                if let Some(expected) = expected_error {
                    let result = result.unwrap_err();
                    assert_eq!(result.kind(), io::ErrorKind::Other);
                    assert_eq!(result.to_string(), expected);
                } else {
                    assert_eq!(result.unwrap(), 42);
                }
                assert_eq!(calls.get(), 1);
                assert_eq!(subtree.output_cleanup_unproven, already_unproven || cleanup_failed);
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sampler_read_failure_does_not_mark_successful_termination_cleanup_as_unproven() {
        let mut subtree = ProcessTree {
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
        };
        let cause = io::Error::from_raw_os_error(libc::EIO);
        let kind = cause.kind();
        let message = format!("the memory sampler failed: {cause}");
        let error = subtree
            .finish_sampled_termination(Ok(()), Err(cause), || Ok(42))
            .expect_err("the sampler failure must be reported after successful cleanup");
        assert_eq!(error.kind(), kind);
        assert_eq!(error.to_string(), message);
        assert!(
            !subtree.output_cleanup_unproven,
            "an accounting failure was recorded as failed cleanup"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_kill_failure_takes_precedence_over_a_sampler_failure() {
        let mut subtree = ProcessTree {
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
        };
        let error = subtree
            .finish_sampled_termination(
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "group kill failed")),
                Err(io::Error::from_raw_os_error(libc::EIO)),
                || Ok(42),
            )
            .expect_err("a failed kill must win over an accounting failure");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "group kill failed");
        assert!(subtree.output_cleanup_unproven, "failed cleanup was recorded as proven");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn successful_sampled_termination_returns_the_reaped_value() {
        let mut subtree = ProcessTree {
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
        };
        let reaped = subtree
            .finish_sampled_termination(Ok(()), Ok(()), || Ok(42))
            .expect("successful cleanup and accounting must return the reaped value");
        assert_eq!(reaped, 42);
        assert!(!subtree.output_cleanup_unproven, "proven cleanup was recorded as unproven");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn terminating_an_already_cleaned_subtree_is_idempotent() {
        let mut subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
        };

        assert_eq!(subtree.terminate().expect("cleanup already completed"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_observes_an_exited_leader_before_sweeping() {
        let actions = RefCell::new(Vec::new());

        kill_with_observation(
            || {
                actions.borrow_mut().push("observe");
                Ok(true)
            },
            |exited| {
                actions.borrow_mut().push(if exited { "sweep exited" } else { "sweep running" });
                Ok(())
            },
            || {
                actions.borrow_mut().push("kill child");
                Ok(())
            },
        )
        .expect("an exited leader with proven cleanup terminates successfully");

        assert_eq!(actions.into_inner(), ["observe", "sweep exited", "kill child"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_rechecks_an_exit_that_races_with_a_permission_error() {
        let actions = RefCell::new(Vec::new());
        let mut observations = [false, true].into_iter();

        kill_with_observation_and_pause(
            || {
                actions.borrow_mut().push("observe");
                Ok(observations.next().expect("only two exit observations are needed"))
            },
            |exited| {
                actions.borrow_mut().push(if exited { "sweep exited" } else { "sweep running" });
                if exited {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                }
            },
            || {
                actions.borrow_mut().push("kill child");
                Ok(())
            },
            || {},
        )
        .expect("the second observation allows the exited-leader cleanup path");

        assert_eq!(
            actions.into_inner(),
            ["observe", "sweep running", "observe", "sweep exited", "kill child"]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_preserves_permission_denial_while_the_leader_is_running() {
        let error = kill_with_observation_and_pause(
            || Ok(false),
            |exited| {
                assert!(!exited, "the leader never exited");
                Err(io::Error::from_raw_os_error(libc::EPERM))
            },
            || Ok(()),
            || {},
        )
        .expect_err("a live group's permission error cannot be accepted as cleanup");

        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_waits_for_an_exiting_leader() {
        let mut observations = [Ok(false), Ok(false), Ok(false), Ok(true)].into_iter();
        let mut observation_count = 0;
        let mut sweeps = Vec::new();
        let mut pauses = 0;
        let mut child_kills = 0;
        let result = kill_with_observation_and_pause(
            || {
                observation_count += 1;
                observations
                    .next()
                    .expect("the scripted sequence covers every expected observation")
            },
            |exited| {
                sweeps.push(exited);
                if exited {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                }
            },
            || {
                child_kills += 1;
                Ok(())
            },
            || pauses += 1,
        );
        result.expect("the observed exit allows the exited-leader sweep to prove cleanup");
        assert_eq!(sweeps, [false, true]);
        assert_eq!(observation_count, 4);
        assert_eq!(pauses, 3);
        assert_eq!(child_kills, 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_bounds_exit_reobservation() {
        let mut observation_count = 0;
        let mut sweeps = Vec::new();
        let mut pauses = 0;
        let mut child_kills = 0;
        let result = kill_with_observation_and_pause(
            || {
                observation_count += 1;
                Ok(false)
            },
            |exited| {
                sweeps.push(exited);
                if exited {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                }
            },
            || {
                child_kills += 1;
                Ok(())
            },
            || pauses += 1,
        );
        let error = result.expect_err("the bounded observations never prove the leader exited");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        assert_eq!(sweeps, [false]);
        assert_eq!(observation_count, EXIT_OBSERVATION_ATTEMPTS + 1);
        assert_eq!(pauses, EXIT_OBSERVATION_ATTEMPTS);
        assert_eq!(child_kills, 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_stops_reobservation_after_external_reap() {
        let mut observations = [Ok(false), Ok(false), Err(io::Error::from_raw_os_error(libc::ECHILD))].into_iter();
        let mut observation_count = 0;
        let mut sweeps = Vec::new();
        let mut pauses = 0;
        let mut child_kills = 0;
        let result = kill_with_observation_and_pause(
            || {
                observation_count += 1;
                observations
                    .next()
                    .expect("the scripted sequence covers every expected observation")
            },
            |exited| {
                sweeps.push(exited);
                if exited {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                }
            },
            || {
                child_kills += 1;
                Ok(())
            },
            || pauses += 1,
        );
        let error = result.expect_err("an external reap revokes the identifiers");
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        assert_eq!(sweeps, [false]);
        assert_eq!(observation_count, 3);
        assert_eq!(pauses, 2);
        assert_eq!(child_kills, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_never_signals_a_group_after_an_external_reap() {
        let error = kill_with_observation(
            || Err(io::Error::from_raw_os_error(libc::ECHILD)),
            |_exited| panic!("the externally reaped group identifier may have been reused"),
            || panic!("the externally reaped child identifier may have been reused"),
        )
        .expect_err("an external reap revokes numeric cleanup capabilities");

        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_kills_the_child_and_preserves_an_observation_error() {
        let actions = RefCell::new(Vec::new());
        let error = kill_with_observation(
            || {
                actions.borrow_mut().push("observe");
                Err(io::Error::from_raw_os_error(libc::EIO))
            },
            |exited| {
                assert!(!exited, "an observation error cannot prove that the leader exited");
                actions.borrow_mut().push("sweep group");
                Err(io::Error::from_raw_os_error(libc::EPERM))
            },
            || {
                actions.borrow_mut().push("kill child");
                Ok(())
            },
        )
        .expect_err("the observation failed even though direct child termination succeeded");

        assert_eq!(actions.into_inner(), ["observe", "sweep group", "kill child"]);
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn termination_stops_signalling_when_a_retry_finds_an_external_reap() {
        let mut calls = 0;
        let error = kill_with_observation_and_pause(
            || {
                calls += 1;
                if calls == 1 {
                    Ok(false)
                } else {
                    Err(io::Error::from_raw_os_error(libc::ECHILD))
                }
            },
            |exited| {
                assert!(!exited, "the group is swept only before the external reap");
                Err(io::Error::from_raw_os_error(libc::EPERM))
            },
            || panic!("the externally reaped child identifier may have been reused"),
            || {},
        )
        .expect_err("an external reap prevents a direct child signal");

        assert_eq!(calls, 2);
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    #[test]
    fn observing_an_already_reaped_subtree_reports_the_exact_reason() {
        let mut subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            #[cfg(unix)]
            group: None,
            #[cfg(unix)]
            slot: None,
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            metered: false,
        };

        let reason = subtree.observe().expect_err("an absent leader was already reaped");

        assert_eq!(reason.to_string(), "the subtree leader was already reaped");
    }

    /// Why the containment tests below are ignored by default, and how to run them.
    ///
    /// Containment across process-group/session changes is not something every host offers. On Linux it needs
    /// a delegated cgroup v2 subtree with the memory controller handed down, which containers, CI
    /// runners and ordinary unprivileged systemd sessions all answer differently; on every other
    /// Unix there is none at all. What the tests that need one must not do is *skip* invisibly.
    /// Returning early leaves them reported as passes, and these are the only tests standing behind
    /// measurement, sealing and the escape a process group has no answer to — so a green run on an
    /// unsupported host silently asserts nothing about any of it, and a regression stays invisible
    /// until somebody happens to run the suite somewhere that can seal. `#[ignore]` says so in the
    /// harness's own vocabulary, in every runner, without a convention anybody has to know to read.
    ///
    /// Not applied on Windows, where a job object is always available: there the capability is not
    /// conditional, so there is nothing for a reader to be told and no reason to make the coverage
    /// opt-in.
    #[cfg(not(windows))]
    const NEEDS_CONTAINMENT: &str =
        "needs a host that can seal a subtree: run with --ignored (on Linux, under `systemd-run --user --scope -p Delegate=yes`)";

    /// Fails an explicitly requested run on a host that cannot seal a subtree, saying what is
    /// missing.
    ///
    /// Reached only when somebody asked for these by name, so the answer is a failure rather than a
    /// skip: they asked for coverage of containment and did not get it, and the reason is the same
    /// one the tool itself would give a user who asked to be protected here.
    fn demand_containment() {
        #[cfg(not(windows))]
        assert!(containment().is_ok(), "{NEEDS_CONTAINMENT}: {:?}", containment().err());

        #[cfg(windows)]
        {
            let result = containment();
            let failure = format!("{:?}", result.as_ref().err());

            assert!(result.is_ok(), "a Windows host always has a job object: {failure}");
        }
    }

    fn wait_for(subtree: &mut ProcessTree) -> ExitStatus {
        loop {
            match subtree.observe().expect("observe") {
                Some(status) => return status,
                None => thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// A command that does nothing and exits successfully, built the same way on every platform
    /// this crate supports, so one test body can assert the same thing on all of them without a
    /// runtime branch that is always dead on whichever platform actually compiled it.
    #[cfg(windows)]
    fn no_op_command() -> Command {
        let mut command = Command::new("cmd");
        let _ = command.args(["/c", "exit 0"]);
        command
    }

    /// A command that does nothing and exits successfully, built the same way on every platform
    /// this crate supports, so one test body can assert the same thing on all of them without a
    /// runtime branch that is always dead on whichever platform actually compiled it.
    #[cfg(not(windows))]
    fn no_op_command() -> Command {
        Command::new("true")
    }

    #[cfg(unix)]
    fn owned_group() -> ProcessTree {
        let prepared = prepare(no_op_command(), MemoryRequest::default()).expect("containment");
        ProcessTree::adopt(prepared.spawn().expect("owned group leader")).expect("watched group")
    }

    #[test]
    fn platform_capacity_and_spawned_id_are_observable() {
        assert!(capacity() > 0);

        let prepared = prepare(no_op_command(), MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let actual_child_id = spawned.child.as_ref().expect("the spawned child is retained").id();
        let id = spawned.id();
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert_eq!(id, actual_child_id);
        assert!(id > 1);
        assert!(wait_for(&mut subtree).success());
    }

    /// Reaping this fake leader instantly reuses its numeric group id for an unrelated process.
    ///
    /// It makes the old race deterministic: a cleanup that reaped before signalling would set
    /// `replacement_signalled`, rather than requiring PID-space wraparound at just the wrong
    /// scheduler instant to expose the fault.
    #[test]
    fn an_observed_exit_sweeps_before_a_reused_group_can_be_signalled() {
        #[derive(Default)]
        struct FakeGroup {
            reaped: bool,
            original_signalled: bool,
            replacement_signalled: bool,
        }

        impl FakeGroup {
            fn sweep(&mut self) {
                if self.reaped {
                    self.replacement_signalled = true;
                } else {
                    self.original_signalled = true;
                }
            }

            fn reap(&mut self) {
                self.reaped = true;
            }
        }

        let group = RefCell::new(FakeGroup::default());
        let result = cleanup_after_observation(
            true,
            || {
                group.borrow_mut().sweep();
                Ok(())
            },
            || {
                group.borrow_mut().reap();
                Ok(())
            },
        );

        assert!(matches!(result, Observation::Reaped(())));

        let mut group = group.into_inner();

        assert!(group.original_signalled, "the original subtree was not swept");
        assert!(
            !group.replacement_signalled,
            "cleanup signalled the replacement group after the leader's id was reused"
        );

        group.reaped = true;
        group.sweep();
        assert!(group.replacement_signalled);
    }

    #[test]
    fn a_cleanup_failure_is_reported_after_the_leader_is_reaped() {
        let reaped = RefCell::new(false);
        let result = cleanup_after_observation(
            true,
            || Err(io::Error::new(io::ErrorKind::PermissionDenied, "group kill failed")),
            || {
                *reaped.borrow_mut() = true;
                Ok(())
            },
        );

        assert!(matches!(
            result,
            Observation::CleanupFailed(ref cause) if cause.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(*reaped.borrow(), "cleanup failure must not leave the child unreaped");
    }

    #[test]
    fn a_reap_failure_is_distinguished_from_a_cleanup_failure() {
        let result = cleanup_after_observation(
            true,
            || Ok(()),
            || Err::<(), _>(io::Error::new(io::ErrorKind::Interrupted, "reap failed")),
        );

        assert!(matches!(
            result,
            Observation::ReapFailed(ref cause) if cause.kind() == io::ErrorKind::Interrupted
        ));

        let result = cleanup_after_observation(
            true,
            || Err(io::Error::new(io::ErrorKind::PermissionDenied, "cleanup failed")),
            || Err::<(), _>(io::Error::new(io::ErrorKind::BrokenPipe, "reap failed")),
        );

        assert!(matches!(
            result,
            Observation::ReapFailed(ref cause) if cause.kind() == io::ErrorKind::BrokenPipe
        ));
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the unreachable closure must match cleanup_after_observation's fallible callback"
    )]
    fn unexpected_observation_step(flag: &RefCell<bool>) -> io::Result<()> {
        *flag.borrow_mut() = true;
        Ok(())
    }

    #[test]
    fn a_pending_observation_neither_cleans_nor_reaps() {
        let cleaned = RefCell::new(false);
        let reaped = RefCell::new(false);
        let result = cleanup_after_observation(
            false,
            || unexpected_observation_step(&cleaned),
            || unexpected_observation_step(&reaped),
        );

        assert!(matches!(result, Observation::Pending));
        assert!(!*cleaned.borrow(), "a live subtree was cleaned as though it had exited");
        assert!(!*reaped.borrow(), "a live subtree leader was waited for");
    }

    #[test]
    fn killing_an_already_exited_child_accepts_the_exit_race() {
        let mut child = no_op_command().spawn().expect("the no-op child starts");
        let _status = child.wait().expect("the no-op child exits");

        kill_if_running(&mut child).expect("an already-exited child needs no further kill");
    }

    #[test]
    fn a_failed_kill_of_a_running_child_preserves_the_kill_error() {
        let kill_error = io::Error::new(io::ErrorKind::PermissionDenied, "kill denied");

        let error = resolve_kill_failure(kill_error, &Ok(None)).expect_err("a live child still needs to be killed");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "kill denied");
    }

    #[test]
    fn a_failed_kill_that_raced_with_exit_is_accepted() {
        let status = no_op_command().status().expect("the no-op child exits");
        let kill_error = io::Error::new(io::ErrorKind::PermissionDenied, "kill denied");

        resolve_kill_failure(kill_error, &Ok(Some(status))).expect("the observed exit wins the kill race");
    }

    #[test]
    fn an_injected_kill_failure_is_preserved_for_a_live_child() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);
        let mut child = command.spawn().expect("the child starts");
        let _armed = faults::arm(faults::Fault::Kill);

        let reason = kill_if_running(&mut child).expect_err("the injected kill failure is reported");

        assert!(reason.to_string().contains("child kill failed"), "{reason}");
        child.kill().expect("the fixture is cleaned up");
        let _status = child.wait().expect("the fixture is reaped");
    }

    /// A request that asks for nothing gets containment without an accounting boundary.
    #[test]
    fn a_run_that_asks_for_no_accounting_reports_no_usage() {
        // Metering is opt-in, and a run that did not ask for it must not be told a peak of zero as
        // though it were a measurement.
        let command = no_op_command();

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        let _status = wait_for(&mut subtree);

        assert_eq!(subtree.usage(), MemoryUsage::default());
    }

    #[test]
    fn a_request_that_asks_for_nothing_is_recognized_as_such() {
        assert!(!MemoryRequest::default().wanted());
        assert!(
            MemoryRequest {
                calibrating: false,
                meter: true,
                limit: None
            }
            .wanted()
        );
        assert!(
            MemoryRequest {
                calibrating: false,
                meter: false,
                limit: Some(1)
            }
            .wanted()
        );
    }

    /// Asking for accounting on a host that cannot provide it fails rather than running anyway.
    #[test]
    fn asking_for_accounting_a_host_cannot_provide_fails_the_spawn() {
        let command = no_op_command();

        // Either the host can meter and this succeeds, or it cannot and the caller is told why.
        // What must never happen is the third thing: a run that believes it is bounded, is not,
        // and finds out when the machine runs out of memory.
        #[cfg(windows)]
        {
            prepare(
                command,
                MemoryRequest {
                    calibrating: false,
                    meter: true,
                    limit: None,
                },
            )
            .expect("Windows always supplies job-object accounting");
        }
        #[cfg(not(windows))]
        match prepare(
            command,
            MemoryRequest {
                calibrating: false,
                meter: true,
                limit: None,
            },
        ) {
            Ok(_guard) => crate::support().expect("metering succeeded, so it is supported"),
            Err(reason) => {
                let expected = if crate::support().is_err() {
                    Situation::Unsupported
                } else {
                    Situation::Refused
                };
                assert_eq!(reason.situation(), expected);
                assert!(!reason.to_string().is_empty(), "a refusal has to say why");
            }
        }
    }

    #[test]
    fn a_contained_child_can_still_be_run_and_waited_for() {
        // Containment must not change what a normal run does, only what a kill reaches. On Windows
        // this is also what says the child was let out of the suspension it is created in: one
        // that was never resumed would hang here rather than exit.
        let command = no_op_command();

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert!(wait_for(&mut subtree).success());
    }

    /// Fails an explicitly requested run on a host that cannot measure a subtree's memory.
    ///
    /// A separate question from sealing, even where the two are answered by the same facility: a
    /// host could grow a boundary it cannot meter, and a test about the reading would then fail for
    /// a reason that has nothing to do with the reading.
    fn demand_measurement() {
        #[cfg(not(windows))]
        assert!(crate::support().is_ok(), "{NEEDS_CONTAINMENT}: {:?}", crate::support().err());

        #[cfg(windows)]
        {
            let result = crate::support();
            let failure = format!("{:?}", result.as_ref().err());

            assert!(result.is_ok(), "a Windows host always accounts for a job object: {failure}");
        }
    }

    /// A metered child's peak is reported through the subtree, on a host that can measure one.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "needs a host that can seal a subtree: run with --ignored (on Linux, under `systemd-run --user --scope -p Delegate=yes`)"
    )]
    fn a_metered_subtree_reports_what_it_used() {
        demand_measurement();

        // The compiled helper rather than a shell pipeline, so that this runs on every platform
        // the tool builds for. Containment and accounting are promises about somebody else's
        // machine, and a fixture that only exists on Unix leaves the whole of the job-object
        // implementation unproven.
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("eat:32"), testing::directive("exit:0")]);

        let prepared = prepare(
            command,
            MemoryRequest {
                calibrating: false,
                meter: true,
                limit: None,
            },
        )
        .expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        let status = wait_for(&mut subtree);
        let usage = subtree.usage();

        assert!(status.success(), "the allocation helper did not complete: {status}");
        assert!(
            usage.peak.is_some_and(|peak| peak >= 32 * 1024 * 1024),
            "the helper holds 32 MiB of page-touched allocations, not a zero or missing peak: {usage:?}"
        );
        assert!(!usage.exhausted, "an unlimited measured workload reported exhaustion: {usage:?}");
    }

    /// A subtree that never got a process group still kills the child directly, rather than
    /// silently doing nothing.
    ///
    /// The conversion from a process id to a group only fails when the id does not fit a signal's
    /// idea of one, which cannot happen on a real Linux host; but `kill` cannot assume the
    /// conversion always succeeded, and this is the fallback that keeps a wrong assumption from
    /// turning into a run that believed it had cut a mutant off while the process kept running.
    #[cfg(unix)]
    #[test]
    fn a_subtree_with_no_group_still_kills_the_child_directly() {
        let mut command = Command::new("sleep");
        let _ = command.arg("30");
        let mut child = command.spawn().expect("spawn");

        let subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
        };

        subtree
            .kill(&mut child)
            .expect("the live child fixture must be killable without a process group");

        let status = child.wait().expect("wait");

        // With no group to signal, the fallback still has to reach the child itself, or a subtree
        // this run could not fully identify would simply be left running.
        assert!(!status.success(), "{status:?}");
    }

    /// A subtree with no job still kills the child directly.
    ///
    /// The Windows counterpart of the fallback above. A job object can fail to be created — an
    /// existing job on the process that forbids nesting, a policy that refuses one — and
    /// containment tolerates that, because killing one process is better than killing none. What
    /// it must not do is decide it has nothing to kill.
    #[cfg(windows)]
    #[test]
    fn a_subtree_with_no_job_still_kills_the_child_directly() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);

        let mut child = command.spawn().expect("spawn");
        let subtree = ProcessTree {
            child: None,
            output_cleanup_unproven: false,
            job: None,
            metered: false,
        };

        subtree
            .kill(&mut child)
            .expect("the live helper fixture must be killable without a job");

        let status = child.wait().expect("wait");

        assert!(!status.success(), "{status:?}");
    }

    #[cfg(windows)]
    #[test]
    fn adopting_the_test_only_jobless_state_preserves_the_running_child() {
        let child = no_op_command().spawn().expect("spawn");
        let spawned = SpawnedCommand {
            child: Some(child),
            guard: Some(SpawnGuard { job: None, metered: false }),
        };
        let mut subtree = ProcessTree::adopt(spawned).expect("jobless test adoption");

        assert!(!subtree.sealed());
        assert!(wait_for(&mut subtree).success());
    }

    #[cfg(windows)]
    fn delayed_marker_child(prefix: &str) -> (tempfile::TempDir, std::net::TcpStream, Child) {
        let work = testing::workdir(prefix);
        let listener = testing::listener();
        let child = Command::new(testing::helper_binary_path().as_std_path())
            .args([
                testing::directive(format_args!("connect:{}", listener.local_addr().expect("bound address"))),
                testing::directive("sleep:30000"),
            ])
            .spawn()
            .expect("spawn");
        let connection = testing::accepted(&listener);
        (work, connection, child)
    }

    /// Even the test-only jobless state retains cleanup-on-drop as a final safety net.
    #[cfg(windows)]
    #[test]
    fn dropping_a_jobless_spawned_command_stops_its_child() {
        let (_work, connection, child) = delayed_marker_child("gamma-jobless-spawned-drop");
        let spawned = SpawnedCommand {
            child: Some(child),
            guard: Some(SpawnGuard { job: None, metered: false }),
        };

        testing::within(Duration::from_secs(10), "dropping a jobless spawned child", move || {
            drop(spawned);
            testing::assert_closed(connection);
        });
    }

    /// `ProcessTree::drop` directly kills a child when no job handle can do it by ownership.
    #[cfg(windows)]
    #[test]
    fn dropping_a_jobless_subtree_stops_its_child() {
        let (_work, connection, child) = delayed_marker_child("gamma-jobless-subtree-drop");
        let subtree = ProcessTree {
            child: Some(child),
            output_cleanup_unproven: false,
            job: None,
            metered: false,
        };

        testing::within(Duration::from_secs(10), "dropping a jobless subtree", move || {
            drop(subtree);
            testing::assert_closed(connection);
        });
    }

    /// A contained child is inside a job object, which is what a later kill reaches through.
    ///
    /// The Windows counterpart of `a_contained_child_leads_its_own_process_group`. Both say the
    /// same thing in the platform's own terms: the descendants can be reached without reaching
    /// this run. It also says the child was let out of the suspension it is created in, since a
    /// process still suspended would never reach the assignment being asserted.
    #[cfg(windows)]
    #[test]
    fn a_contained_child_is_placed_inside_a_job() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");
        let inside = job::in_any_job(subtree.child());

        let _reaped = subtree.terminate();

        assert_eq!(inside, Some(true), "the contained child was left outside every job");
    }

    /// A subtree that never claimed a slot in the interrupt registry drops without touching it.
    ///
    /// `forget` releases whatever an interrupt would otherwise signal, and a slot of `None` means
    /// this subtree was never registered in the first place — calling it anyway would release
    /// whatever unrelated child had since taken slot zero, and an interrupt would then miss the
    /// group it was meant to kill and take a stranger's instead.
    #[cfg(unix)]
    #[test]
    fn a_subtree_with_no_watched_slot_drops_without_touching_the_registry() {
        let owner = owned_group();
        let slot = owner.slot.expect("the owned group has a watch slot");
        let group = owner.group.expect("the unreaped leader pins its group");
        let subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
        };

        drop(subtree);
        assert_eq!(
            interrupt::watched(slot),
            group,
            "an unregistered drop changed an owned registration"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_an_empty_subtree_releases_its_watched_slot() {
        let owner = owned_group();
        let group = owner.group.expect("the unreaped leader pins its group");
        let spawning = interrupt::spawning();
        let slot = spawning.watch(group).expect("a free slot");
        let subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: Some(group),
            slot: Some(slot),
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
        };

        drop(subtree);

        assert_eq!(interrupt::watched(slot), 0, "drop retained an empty subtree's watch slot");
    }

    /// Releasing a subtree frees its slot there and then, rather than at the drop.
    ///
    /// Every path that reaps a child releases before it drains that child's output, and the drain
    /// is the long part: a slot still naming a reaped pid is a slot naming whatever took the id
    /// next, and the interrupt handler kills what the slot names.
    #[cfg(unix)]
    #[test]
    fn releasing_a_subtree_frees_its_slot_immediately_rather_than_at_drop() {
        let owner = owned_group();
        let group = owner.group.expect("the unreaped leader pins its group");
        let spawning = interrupt::spawning();
        let slot = spawning.watch(group).expect("a free slot");

        let mut subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: Some(group),
            slot: Some(slot),
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
        };

        assert_eq!(interrupt::watched(slot), group, "the slot names this subtree's group");
        assert!(!subtree.released(), "a subtree still holding a slot is not released");

        subtree.release();

        assert_eq!(
            interrupt::watched(slot),
            0,
            "releasing must free the slot without waiting for the drop"
        );
        assert!(subtree.released(), "and must say so, since the drain ordering is asserted on it");

        // Whatever claims the slot next belongs to a different child, so neither a second release
        // nor the drop that follows may take it away from them.
        let replacement = owned_group();
        let replacement_group = replacement.group.expect("the replacement leader pins its group");
        let taken = spawning.watch(replacement_group).expect("a free slot");

        subtree.release();
        drop(subtree);

        assert_eq!(interrupt::watched(taken), replacement_group, "a later child's slot must survive");

        interrupt::forget(taken, replacement_group);
    }

    #[cfg(unix)]
    #[test]
    fn a_subtree_reaped_elsewhere_revokes_its_numeric_group_capabilities() {
        let owner = owned_group();
        let group = owner.group.expect("the unreaped leader pins its group");
        let spawning = interrupt::spawning();
        let slot = spawning.watch(group).expect("a free slot");
        let mut subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: Some(group),
            slot: Some(slot),
            #[cfg(target_os = "linux")]
            cgroup: None,
            #[cfg(target_os = "linux")]
            metered: false,
        };

        subtree.revoke_group().expect("there is no sealed boundary to revoke");

        assert!(subtree.released(), "the stale interrupt slot remains active");
        assert_eq!(subtree.group, None, "drop could still signal a reused process-group id");
    }

    #[cfg(unix)]
    #[test]
    fn a_reaped_elsewhere_error_includes_a_boundary_cleanup_failure() {
        let error = with_cleanup_failure(
            io::Error::from(io::ErrorKind::NotFound),
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "cgroup kill failed")),
        );

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error.to_string().contains("cgroup kill failed"),
            "the boundary cleanup failure was hidden: {error}"
        );
    }

    /// Forgetting a slot past the end of the registry does nothing, rather than panicking.
    ///
    /// The slot a `ProcessTree` carries always came from `watch`, which never hands out an
    /// out-of-range index; but `forget` runs from a `Drop` implementation, where a panic would abort
    /// whatever mutant run was unwinding through it instead of merely leaving one interrupt
    /// registration stale.
    #[cfg(unix)]
    #[test]
    fn forgetting_an_out_of_range_slot_does_nothing() {
        let owner = owned_group();
        let slot = owner.slot.expect("the owned group has a watch slot");
        let group = owner.group.expect("the unreaped leader pins its group");
        interrupt::forget(usize::MAX, 1);
        assert_eq!(
            interrupt::watched(slot),
            group,
            "out-of-range release changed an owned registration"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_contained_child_leads_its_own_process_group() {
        // Which is what makes the group signal reach the descendants without reaching this run.
        let mut command = Command::new("sh");
        let _ = command.args(["-c", "sleep 30"]);

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let spawned = prepared.spawn().expect("spawn");
        let id = i32::try_from(spawned.id()).expect("pid");

        assert_eq!(group::group_of(id), Some(id));

        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");
        let _reaped = subtree.terminate();
    }

    /// Killing a subtree stops a grandchild that outlived its parent, on every platform.
    ///
    /// The whole point of containment: a test that spawned something is not cut off by killing the
    /// harness. The grandchild deliberately outlives its parent, which is the shape that leaves an
    /// orphan holding the scratch tree and the caller's pipe.
    ///
    /// The grandchild holds a readiness connection until it dies; EOF positively observes cleanup.
    #[test]
    fn killing_the_subtree_reaches_a_grandchild() {
        let listener = testing::listener();
        let address = listener.local_addr().expect("bound address");

        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.arg(testing::directive(format_args!("spawn:connect:{address}|sleep:30000")));
        let _ = command.arg(testing::directive("sleep:30000"));

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        let connection = testing::accepted(&listener);
        testing::within(Duration::from_secs(10), "terminating a leader and grandchild", move || {
            let reaped = subtree.terminate().expect("subtree cleanup");
            assert!(
                reaped.is_some_and(|status| !status.success()),
                "cleanup must kill the sleeping leader"
            );
            testing::assert_closed(connection);
        });
    }

    #[cfg(target_os = "linux")]
    fn linux_unsealed_tree(mut command: Command) -> ProcessTree {
        use std::os::unix::process::CommandExt as _;

        interrupt::arm().expect("terminal-signal protection");
        let _ = command.process_group(0);
        let prepared = PreparedCommand {
            command,
            guard: SpawnGuard {
                spawning: window().expect("a protected spawn window"),
                cgroup: None,
                metered: false,
            },
        };
        ProcessTree::adopt(prepared.spawn().expect("an explicitly unsealed spawn")).expect("unsealed adoption")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_unsealed_cleanup_ends_separate_group_threads_without_killing_unrelated_members() {
        use std::io::Read as _;

        testing::within(Duration::from_secs(15), "unsealed separate-group cleanup", || {
            for join_unrelated in [false, true] {
                let mut sentinel_command = Command::new(testing::helper_binary_path().as_std_path());
                let _ = sentinel_command.arg(testing::directive("sleep:30000"));
                let mut sentinel = linux_unsealed_tree(sentinel_command);
                let sentinel_group = sentinel.group.expect("the sentinel owns a distinct group");

                let listener = testing::listener();
                let address = listener.local_addr().expect("bound address");
                let launch = if join_unrelated {
                    format!("join:{sentinel_group}")
                } else {
                    "thread-flee".to_owned()
                };
                let mut command = Command::new(testing::helper_binary_path().as_std_path());
                let _ = command.arg(testing::directive(format_args!(
                    "{launch}:connect-pid:{address}|thread-sleep:30000"
                )));
                let _ = command.arg(testing::directive("sleep:30000"));
                let mut subtree = linux_unsealed_tree(command);
                assert!(!subtree.sealed());
                let mut connection = testing::accepted(&listener);
                connection.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut bytes = [0; 4];
                connection.read_exact(&mut bytes).unwrap();
                let descendant = cargo_gamma_unsafe::process::Process::open(i32::from_le_bytes(bytes)).unwrap();
                assert_ne!(descendant.group().unwrap(), subtree.group);

                let cleaned = subtree.terminate();
                connection.set_nonblocking(true).unwrap();
                let closed = matches!(connection.read(&mut [0_u8]), Ok(0));
                let terminal = descendant.threads_exited().unwrap();
                let sentinel_alive = sentinel.observe().unwrap().is_none();
                let _reaped = sentinel.terminate().expect("sentinel cleanup");
                cleaned.expect("unsealed descendant cleanup");
                assert!(closed, "the descendant's socket must already be closed when cleanup returns");
                assert!(terminal, "no descendant thread may outlive cleanup");
                assert!(sentinel_alive, "joining a group must not make its unrelated members owned");
            }
        });
    }

    /// Killing a subtree reaches a grandchild that left the process group.
    ///
    /// This is the escape a process group has no answer to. `setsid` and `setpgid` cost one
    /// unprivileged call, and afterwards every signal to the group misses the escapee: it outlives
    /// the timeout, the cancellation and the interrupt cleanup, holding the scratch tree and the
    /// pipe the run is still reading. Build scripts, test harnesses and daemons started by tests do
    /// this deliberately.
    ///
    /// A cgroup leaf and a job object retain members across group/session changes, which is why one is
    /// created for every launch rather than only for a launch that asked to be measured. The
    /// request here asks for neither measurement nor a ceiling, so a containment tied to accounting
    /// would leave this grandchild running.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "needs a host that can seal a subtree: run with --ignored (on Linux, under `systemd-run --user --scope -p Delegate=yes`)"
    )]
    fn killing_the_subtree_reaches_a_grandchild_that_left_the_process_group() {
        demand_containment();

        let listener = testing::listener();
        let address = listener.local_addr().expect("bound address");

        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.arg(testing::directive(format_args!("flee:connect:{address}|sleep:30000")));
        let _ = command.arg(testing::directive("sleep:30000"));

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        assert!(
            prepared.sealed(),
            "a host that reports it can seal a subtree must seal one that asked for no accounting"
        );

        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert!(subtree.sealed(), "the adopted subtree gave up the boundary its guard carried");

        let connection = testing::accepted(&listener);
        testing::within(Duration::from_secs(10), "terminating an escaped grandchild", move || {
            let reaped = subtree.terminate().expect("subtree cleanup");
            assert!(
                reaped.is_some_and(|status| !status.success()),
                "cleanup must kill the sleeping leader"
            );
            testing::assert_closed(connection);
        });
    }

    /// An unmetered launch is still sealed, and still reports no measurement.
    ///
    /// The two halves of the same decision. Containment stopped being conditional on the request,
    /// so the request now decides one thing only: whether the boundary's readings are reported. A
    /// leaf created for containment alone must not start answering a question nobody asked.
    #[test]
    #[cfg_attr(
        not(windows),
        ignore = "needs a host that can seal a subtree: run with --ignored (on Linux, under `systemd-run --user --scope -p Delegate=yes`)"
    )]
    fn an_unmetered_launch_is_sealed_but_reports_no_usage() {
        demand_containment();

        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.arg(testing::directive("exit:0"));

        let request = MemoryRequest::default();

        assert!(!request.wanted(), "the default request asks for neither measurement nor a ceiling");

        let prepared = prepare(command, request).expect("containment");

        assert!(prepared.sealed(), "an unmetered launch was left in an escapable boundary");

        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        let _reaped = subtree.terminate();

        assert_eq!(
            subtree.usage(),
            MemoryUsage::default(),
            "a boundary created for containment alone reported a measurement nobody asked for"
        );
    }

    /// What the host says about sealing is what every launch on it then does.
    ///
    /// A run announces best-effort containment once, before it executes anything the repository
    /// controls, and that announcement is worth nothing if the per-launch answer can differ from it.
    #[test]
    fn the_host_answer_about_sealing_matches_what_a_launch_gets() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.arg(testing::directive("exit:0"));

        #[cfg(windows)]
        let prepared = prepare(command, MemoryRequest::default()).expect("Windows always seals launches with a job object");
        #[cfg(not(windows))]
        let Ok(prepared) = prepare(command, MemoryRequest::default()) else {
            // A refusal is the other permitted answer, and never a silent degradation.
            return;
        };

        assert_eq!(
            prepared.sealed(),
            containment().is_ok(),
            "a launch was sealed differently from what the host reported before the run started"
        );

        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");
        let _reaped = subtree.terminate();
    }

    #[test]
    fn dropping_an_unreleased_subtree_reaps_its_leader_and_grandchild() {
        let listener = testing::listener();
        let address = listener.local_addr().expect("bound address");

        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command
            .arg(testing::directive(format_args!("spawn:connect:{address}|sleep:30000")))
            .arg(testing::directive("sleep:30000"));

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let subtree = ProcessTree::adopt(spawned).expect("adoption");

        let connection = testing::accepted(&listener);
        testing::within(Duration::from_secs(10), "dropping a leader and grandchild", move || {
            drop(subtree);
            testing::assert_closed(connection);
        });
    }

    /// The fixture the test above rests on really does outlive its parent and really does finish.
    ///
    /// Without this, a helper whose `spawn` quietly did nothing would make that test pass by
    /// producing no grandchild to reach — the exact shape of a test that cannot fail.
    #[test]
    fn an_unkilled_grandchild_outlives_its_parent_and_finishes() {
        let work = testing::workdir("gamma-grandchild-control");
        let base = Utf8Path::from_path(work.path()).expect("the temporary path is UTF-8");
        let (started, release, finished) = (base.join("started"), base.join("release"), base.join("finished"));

        let mut child = Command::new(testing::helper_binary_path().as_std_path())
            .arg(testing::directive(format_args!(
                "spawn:touch:{started}|wait:{release}|touch:{finished}"
            )))
            .arg(testing::directive("exit:0"))
            .spawn()
            .expect("spawn");

        assert!(child.wait().expect("wait").success());

        testing::wait_until("the grandchild after its parent exits", || started.exists());

        assert!(!finished.exists(), "the grandchild ignored the release gate");
        fs::write(release.as_std_path(), "").expect("release the orphaned grandchild");
        testing::wait_until("the orphaned grandchild's released work", || finished.exists());
    }

    /// Runs one of the self-interrupting inner tests below, and reports the pid it spawned.
    ///
    /// In a subprocess, because the thing under test ends by re-raising a terminal signal and
    /// killing whoever is running it.
    #[cfg(unix)]
    fn interrupted_run(inner: &str) -> i32 {
        use std::os::unix::process::ExitStatusExt as _;

        let program = env::args().next().expect("this test binary");
        let mut child = Command::new(&program)
            .args(["--exact", "--nocapture", &format!("process_tree::tests::{inner}")])
            .env("GAMMA_INTERRUPT_CHILD", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn");

        // Read line by line and only as far as the marker, rather than to end of file: the child
        // the inner test spawns inherits this pipe, so reading it to the end would wait out that
        // child — and this test is about to ask whether the interrupt cut it short, which is a
        // question already answered yes by anything that waited for it first.
        //
        // The marker is looked for anywhere in a line rather than as a line of its own, because the
        // harness running the inner test writes its own progress on the same line when it is
        // running single-threaded, which is what an inherited `RUST_TEST_THREADS` makes it do.
        let reported = {
            let said = child.stdout.take().expect("pipe");

            io::BufReader::new(said)
                .lines()
                .find_map(|line| {
                    let text = line.ok()?;
                    let (_before, rest) = text.split_once("grandchild ")?;

                    rest.split_whitespace().next()?.parse().ok()
                })
                .expect("the inner test reports the pid it spawned")
        };

        let status = child.wait().expect("the interrupted test process is reaped");
        assert!(
            status.signal().is_some(),
            "the self-interrupting helper returned instead of dying of a signal"
        );

        reported
    }

    /// Marks a re-run of this test binary as the inner half of an isolated test.
    ///
    /// The name is on the child's environment rather than on its command line because the command
    /// line belongs to the test harness, which would reject an argument it does not know.
    #[cfg(unix)]
    const ISOLATED_CHILD: &str = "GAMMA_ISOLATED_CHILD";

    /// Runs one of the inner tests below in a process of its own, and pins what it reported.
    ///
    /// For the tests whose subject is process-global state that cannot be put back: the interrupt
    /// registry's write-once "a run is being interrupted" flag, and the fixed set of watch slots
    /// every thread in the process shares. Run in this process, each would sabotage whatever the
    /// harness happened to schedule beside or after it — a refusal every later `prepare` inherits,
    /// or a registry with no free slot — and, being a matter of scheduling, would do so on some
    /// machines and not others. A subprocess gives each one a registry it is free to ruin.
    ///
    /// The marker is required rather than the exit status alone, because a filter that matched
    /// nothing — a renamed inner test, say — is also a successful run of zero tests.
    #[cfg(unix)]
    fn isolated_run(inner: &str, marker: &str) {
        let program = env::args().next().expect("this test binary");
        let outcome = Command::new(&program)
            .args(["--exact", "--nocapture", &format!("process_tree::tests::{inner}")])
            .env(ISOLATED_CHILD, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("this test binary can be re-run");

        let said = String::from_utf8_lossy(&outcome.stdout);
        let complained = String::from_utf8_lossy(&outcome.stderr);

        assert!(
            outcome.status.success(),
            "the isolated `{inner}` failed: {:?}\n{said}\n{complained}",
            outcome.status
        );
        assert!(
            said.contains(marker),
            "the isolated `{inner}` did not report `{marker}`\n{said}\n{complained}"
        );
    }

    /// Whether a process has gone within a couple of seconds, which is what a kill looks like.
    #[cfg(unix)]
    fn gone_soon(pid: i32) -> bool {
        for _attempt in 0..200 {
            if !group::exists(pid) {
                return true;
            }

            thread::sleep(Duration::from_millis(10));
        }

        false
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupt_takes_the_children_with_it() {
        // A child in its own process group no longer dies with the terminal's `Ctrl-C`, so the run
        // has to take it along deliberately.
        testing::within(testing::WATCHDOG, "an interrupt with a child watched", || {
            let reported = interrupted_run("spawns_a_child_then_interrupts_itself");

            assert!(gone_soon(reported), "the child outlived the interrupt");
        });
    }

    /// A signal arriving between the spawn and the registration still takes the child.
    ///
    /// The window that would lose it: the child exists, leads a process group of its own, and
    /// nothing has been told about that group, so a handler scanning the registry finds nothing to
    /// kill and re-raises — the run dies of the signal and the child, which the terminal's signal
    /// never reached either, goes on running. Delivered on the spawning thread itself, which is
    /// both the deterministic way to land in the window and the case a handler cannot wait its way
    /// out of.
    #[cfg(unix)]
    #[test]
    fn an_interrupt_inside_the_spawn_window_still_takes_the_child() {
        testing::within(testing::WATCHDOG, "an interrupt inside the spawn window", || {
            let reported = interrupted_run("interrupts_itself_between_the_spawn_and_the_registration");

            assert!(gone_soon(reported), "the child created inside the spawn window survived");
        });
    }

    /// The inner half of the test above: contains a child, then interrupts itself.
    ///
    /// Inert unless the outer test asked for it, since it deliberately kills the process it runs in.
    #[cfg(unix)]
    #[test]
    fn spawns_a_child_then_interrupts_itself() {
        if env::var_os("GAMMA_INTERRUPT_CHILD").is_none() {
            return;
        }

        let mut command = Command::new("sleep");
        let _ = command.arg("60");

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        // Deliberately never waited on: this process is about to be killed by the signal it is
        // here to raise, and the point of the test is what happens to the child when it is.
        let spawned = prepared.spawn().expect("spawn");
        let subtree = ProcessTree::adopt(spawned).expect("adoption");

        println!("grandchild {}", subtree.id());

        // Kept alive so the slot stays claimed, which is exactly the state a run is in when the
        // interrupt arrives.
        mem::forget(subtree);

        group::raise_interrupt();

        thread::sleep(Duration::from_secs(30));
    }

    /// The inner half of the window test: interrupts itself with the child spawned and unwatched.
    ///
    /// Inert unless the outer test asked for it, since it deliberately kills the process it runs
    /// in. The signal is raised on this thread, so the handler runs here — the one case a handler
    /// could not have waited its way out of, because the thread it would be waiting for is the one
    /// it is running on.
    #[cfg(unix)]
    #[test]
    fn interrupts_itself_between_the_spawn_and_the_registration() {
        if env::var_os("GAMMA_INTERRUPT_CHILD").is_none() {
            return;
        }

        let mut command = Command::new("sleep");
        let _ = command.arg("60");

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let spawned = prepared.spawn().expect("spawn");

        // Said before the signal, because nothing after the adoption below runs: the guard's window
        // closes inside it, and closing the last window of an interrupted run ends this process.
        println!("grandchild {}", spawned.id());

        group::raise_interrupt();

        // Reached only because the handler deferred rather than re-raising, which is the protocol
        // this test exists for. Registering the group is also what kills it.
        let subtree = ProcessTree::adopt(spawned).expect("adoption");

        mem::forget(subtree);

        thread::sleep(Duration::from_secs(30));
    }

    /// The terminal's *other* stop keystroke takes the children too.
    ///
    /// `Ctrl-\\` sends `SIGQUIT` to the whole foreground process group — but containment has
    /// already moved every child out of that group precisely so the terminal cannot reach it, so a
    /// signal this run does not handle kills the run alone and leaves the entire subtree alive
    /// holding its scratch trees. Handling `SIGINT` and not `SIGQUIT` is therefore not a smaller
    /// version of the same guarantee, it is the absence of it on one keystroke.
    #[cfg(unix)]
    #[test]
    fn a_quit_takes_the_children_with_it_too() {
        testing::within(testing::WATCHDOG, "a quit with a child watched", || {
            let reported = interrupted_run("spawns_a_child_then_quits_itself");

            assert!(gone_soon(reported), "the child outlived the quit");
        });
    }

    /// A second signal arriving during a deferred interrupt still ends with the child dead.
    ///
    /// The disposition has to survive its own delivery for this to hold. Where it does not — the
    /// System V reading of `signal()`, which POSIX permits — the first signal resets the handler to
    /// the default, and since that first handler *deferred* rather than dying, the second signal
    /// terminates the run outright: nothing sweeps the registry, and every contained child survives
    /// in a group nothing signalled. Inert on glibc, musl and the BSDs, which all give the other
    /// reading; the explicit `sigaction` flags are what make it true everywhere, and
    /// `every_terminal_signal_is_armed_to_survive_its_own_delivery` is what checks them.
    #[cfg(unix)]
    #[test]
    fn a_second_interrupt_during_a_deferred_one_still_takes_the_child() {
        testing::within(testing::WATCHDOG, "a second interrupt while deferred", || {
            let reported = interrupted_run("interrupts_itself_twice_with_a_window_open");

            assert!(gone_soon(reported), "the child survived the second interrupt");
        });
    }

    /// The inner half of the quit test: contains a child, then quits on itself.
    ///
    /// Inert unless the outer test asked for it, since it deliberately kills the process it runs in.
    #[cfg(unix)]
    #[test]
    fn spawns_a_child_then_quits_itself() {
        if env::var_os("GAMMA_INTERRUPT_CHILD").is_none() {
            return;
        }

        let mut command = Command::new("sleep");
        let _ = command.arg("60");

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let spawned = prepared.spawn().expect("spawn");
        let subtree = ProcessTree::adopt(spawned).expect("adoption");

        println!("grandchild {}", subtree.id());

        // Kept alive so the slot stays claimed, which is the state a run is in when the signal
        // arrives.
        mem::forget(subtree);

        group::raise_quit();

        thread::sleep(Duration::from_secs(30));
    }

    /// The inner half of the two-signal test: defers one interrupt, then takes another.
    ///
    /// Inert unless the outer test asked for it, since it deliberately kills the process it runs
    /// in. The child is watched before either signal, and a second window is then held open so the
    /// handler defers instead of dying — which is the only state in which a reset disposition can
    /// be observed, because it is the only one where the run is still alive to receive a second
    /// signal. Closing that window is what finally performs the death, and the sweep with it.
    #[cfg(unix)]
    #[test]
    fn interrupts_itself_twice_with_a_window_open() {
        if env::var_os("GAMMA_INTERRUPT_CHILD").is_none() {
            return;
        }

        let mut command = Command::new("sleep");
        let _ = command.arg("60");

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let spawned = prepared.spawn().expect("spawn");
        let subtree = ProcessTree::adopt(spawned).expect("adoption");

        // A second window, for a spawn that never happens: it is what makes the handler defer.
        let mut pending = Command::new("sleep");
        let _ = pending.arg("60");

        let held = prepare(pending, MemoryRequest::default()).expect("containment");

        // Said before either signal, because the run ends inside the drop below.
        println!("grandchild {}", subtree.id());

        mem::forget(subtree);

        group::raise_interrupt();

        // Reached only because the handler deferred. Under a disposition that reset on delivery,
        // this second raise is the default action and the child below is never swept.
        group::raise_interrupt();

        // Closing the last window is what kills the watched group and then this process.
        drop(held);

        thread::sleep(Duration::from_secs(30));
    }

    /// The accounting boundary is built before the spawn window opens, not inside it.
    ///
    /// An open window is the run's whole response to `Ctrl-C` held back: `Registry::interrupt` sees
    /// a spawn in flight, declines to die, and defers to whoever closes the last window. That is
    /// exactly right for the interval it exists to cover — a child that exists but is not yet
    /// watched — and exactly wrong for anything else, because nothing bounds how long the other
    /// work takes. Creating a cgroup is a `mkdir` and several interface-file writes, and on the
    /// first contained spawn of a run it can be a whole controller discovery and a process
    /// migration; on a filesystem that stalls, holding the window across it turns `SIGINT`,
    /// `SIGTERM`, `SIGHUP` and `SIGQUIT` into signals the run absorbs until somebody reaches for
    /// `SIGKILL`. Nothing exists to protect until `spawn`, so the window is worth opening only
    /// after every fallible step before it has succeeded.
    ///
    /// Read from which failure comes back when both steps are asked to fail: the first one to run
    /// is the one that reports, so this pins the order rather than the timing, which is the part a
    /// future edit could quietly reverse.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_accounting_boundary_is_built_before_the_spawn_window_opens() {
        let boundary = faults::arm(faults::Fault::Boundary);
        let window = faults::arm(faults::Fault::Window);

        let command = Command::new("true");
        let reason = prepare(
            command,
            MemoryRequest {
                calibrating: false,
                meter: true,
                limit: None,
            },
        )
        .expect_err("both steps were asked to fail, so containment cannot have succeeded");

        assert!(
            reason.to_string().contains("accounting boundary"),
            "the spawn window was opened before the accounting boundary was built: {reason}"
        );

        drop((boundary, window));
    }

    /// This crate's own watch-limit wrapper reports the shared registry's real capacity.
    #[cfg(unix)]
    #[test]
    fn capacity_matches_the_shared_interrupt_registry() {
        assert_eq!(capacity(), interrupt::capacity());
    }

    /// Backing off closes the spawn window, waits, and reopens a fresh one for the retry.
    #[test]
    fn backing_off_reopens_the_window_after_the_wait() {
        let command = no_op_command();
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let prepared = prepared
            .backoff(Duration::from_millis(1))
            .expect("the window reopens after the wait");

        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert!(wait_for(&mut subtree).success());
    }

    #[test]
    fn backing_off_waits_before_reopening_the_window() {
        let command = no_op_command();
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let delay = Duration::from_millis(20);
        let started = Instant::now();

        let prepared = prepared.backoff(delay).expect("the window reopens after the wait");
        let elapsed = started.elapsed();

        assert!(
            elapsed >= delay,
            "spawn retry resumed before its requested backoff elapsed: {elapsed:?}"
        );

        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");
        let _status = subtree.terminate().expect("termination");
    }

    /// A window fault refuses to open a spawn window, rather than reaching the real registry.
    #[cfg(unix)]
    #[test]
    fn a_window_fault_refuses_to_open() {
        let armed = faults::arm(faults::Fault::Window);

        let reason = window().expect_err("the fault should refuse the window");

        assert!(reason.to_string().contains("being interrupted"), "{reason}");

        drop(armed);
    }

    #[test]
    fn an_adopt_refusal_preserves_an_additional_cleanup_failure() {
        let prepared = prepare(no_op_command(), MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let _adopt = faults::arm(faults::Fault::Adopt);
        let _cleanup = faults::arm(faults::Fault::AbandonCleanup);

        let reason = ProcessTree::adopt(spawned).expect_err("the adoption and cleanup faults are reported");

        assert!(reason.to_string().contains("cleanup of the refused child also failed"), "{reason}");
        assert_eq!(
            std::error::Error::source(&reason)
                .expect("cleanup failure is retained as the cause")
                .to_string(),
            "abandonment cleanup failed as requested by a test"
        );
    }

    /// Once a real interrupt has begun, a fresh window refuses to open — proven with a real signal
    /// rather than a fault, since the two checks inside `window` are otherwise indistinguishable.
    ///
    /// Run in a subprocess of its own. The registry's "a run is being interrupted" flag is
    /// process-wide and write-once, and the window this test has to hold open to survive the signal
    /// is a slot that is never given back, so an in-process run would leave every later `prepare`
    /// in the suite refusing to open a window and one slot short forever. Which tests that hit is
    /// a matter of harness scheduling, so the damage would show up on some machines and not others.
    #[cfg(unix)]
    #[test]
    fn window_refuses_to_open_once_a_real_interrupt_has_begun() {
        testing::within(testing::WATCHDOG, "a window refused after a real interrupt", || {
            isolated_run("a_real_interrupt_closes_the_registry_to_new_windows", "the window was refused");
        });
    }

    /// The inner half of the test above: interrupts its own process and asks for another window.
    ///
    /// Inert unless the outer test asked for it, since it ruins the registry of whatever process it
    /// runs in. The interrupt is delivered while a spawn window is already held open, so the
    /// production handler defers instead of dying: this is real `SIGINT` delivery through the real
    /// handler, not a substitute. The held window is never dropped for real afterward — only
    /// forgotten — so that `Spawning::drop`'s own real reaction to the now-interrupted registry
    /// (dying of the signal) cannot run and turn the clean exit of this subprocess into a signal death
    /// the outer test would read as a failure.
    #[cfg(unix)]
    #[test]
    fn a_real_interrupt_closes_the_registry_to_new_windows() {
        if env::var_os(ISOLATED_CHILD).is_none() {
            return;
        }

        interrupt::arm().expect("the interrupt handlers install on this host");

        let holding = interrupt::spawning();

        group::raise_interrupt();

        let reason = window().expect_err("a window must not open once a real interrupt has begun");

        assert!(reason.to_string().contains("being interrupted"), "{reason}");

        mem::forget(holding);

        println!("the window was refused");
    }

    /// A prepare fault refuses to install containment at all, before anything is spawned.
    #[test]
    fn a_prepare_fault_refuses_to_install_containment() {
        let armed = faults::arm(faults::Fault::Prepare);

        let command = no_op_command();
        let reason = prepare(command, MemoryRequest::default()).expect_err("the fault should refuse containment");

        assert!(reason.to_string().contains("could not be installed"), "{reason}");

        drop(armed);
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_job_creation_failure_reports_the_exact_containment_reason() {
        let _armed = faults::arm(faults::Fault::JobCreate);

        let reason = prepare(no_op_command(), MemoryRequest::default()).expect_err("the job creation fault refuses containment");

        assert_eq!(
            reason.to_string(),
            "a Windows job object could not be created, so this test binary's descendants could not be contained"
        );
    }

    /// A failed spawn returns the one preparation so the same launch can be attempted again.
    ///
    /// The Linux path appends a pre-exec step that moves the child into one specific leaf, and a
    /// `Command` keeps every step it is handed. A command prepared twice would walk its child
    /// through two leaves while reporting only one as its boundary, or — once the first boundary
    /// had been dropped and its leaf removed — through a directory that no longer exists, failing
    /// the spawn outright. Neither is reachable, because [`prepare`] consumes the command and
    /// [`PreparedCommand`] never hands its command back. Instead, [`SpawnFailure`] returns the
    /// prepared state only when no child was created; a success advances to [`SpawnedCommand`] and
    /// cannot spawn again. This pins that retry belongs only to the failed-spawn transition.
    #[test]
    fn a_failed_spawn_returns_the_preparation_for_retry() {
        let sandbox = tempfile::tempdir().expect("temporary directory");
        let working_directory = sandbox.path().join("created-after-first-attempt");
        let mut command = no_op_command();
        let _ = command.current_dir(&working_directory);
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");

        let failed = prepared
            .spawn()
            .expect_err("the absent working directory makes the first spawn fail");
        assert!(
            matches!(failed.cause().kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory),
            "the missing working directory should prevent the spawn: {failed}"
        );
        assert_ne!(failed.to_string(), "");
        let source = failed
            .source()
            .and_then(|cause| cause.downcast_ref::<io::Error>())
            .expect("the source is the spawn error");
        assert_eq!(source.kind(), failed.cause().kind());
        let (_reason, prepared) = failed.into_parts();

        fs::create_dir(&working_directory).expect("working directory");

        let spawned = prepared.spawn().expect("the returned preparation spawns");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert!(wait_for(&mut subtree).success());
    }

    /// An adopt fault abandons the freshly spawned child and refuses to hand back a subtree.
    #[test]
    fn an_adopt_fault_abandons_the_child_and_refuses() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        #[cfg(unix)]
        let pid = i32::try_from(spawned.id()).expect("pid fits");

        let armed = faults::arm(faults::Fault::Adopt);
        let reason = ProcessTree::adopt(spawned).expect_err("the fault should refuse adoption");

        assert!(reason.to_string().contains("would not take the child"), "{reason}");
        #[cfg(unix)]
        assert!(gone_soon(pid), "an adopt fault must still kill the child it refused");

        drop(armed);
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_job_assignment_failure_reports_the_exact_cleanup_reason() {
        let prepared = prepare(no_op_command(), MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let _armed = faults::arm(faults::Fault::JobAssign);

        let reason = ProcessTree::adopt(spawned).expect_err("the assignment fault refuses adoption");

        assert_eq!(
            reason.to_string(),
            "a Windows job object could not be given the test binary it was created for, so its descendants could not be terminated safely"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_child_resume_failure_reports_the_exact_cleanup_reason() {
        let prepared = prepare(no_op_command(), MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let _armed = faults::arm(faults::Fault::JobResume);

        let reason = ProcessTree::adopt(spawned).expect_err("the resume fault refuses adoption");

        assert_eq!(
            reason.to_string(),
            "a Windows test binary could not be resumed inside the containment boundary holding it"
        );
    }

    fn captured_no_op_subtree() -> ProcessTree {
        let mut command = no_op_command();
        let _ = command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");

        ProcessTree::adopt(spawned).expect("adoption")
    }

    #[test]
    fn contained_output_forwards_memory_policy_and_propagates_both_containment_failures() {
        let request = MemoryRequest {
            meter: true,
            limit: Some(1234),
            calibrating: false,
        };
        let reason = output_with(no_op_command(), request, |command, forwarded| {
            drop(command);
            assert_eq!(forwarded.meter, request.meter);
            assert_eq!(forwarded.limit, request.limit);
            Err(PlatformError::new_static(Situation::Refused, "policy preparation failed"))
        })
        .expect_err("preparation errors remain containment errors");
        assert!(matches!(reason, OutputError::Containment(_)));
        assert!(reason.to_string().contains("policy preparation failed"), "{reason}");
        let _adopt = faults::arm(faults::Fault::Adopt);
        let reason = output(no_op_command(), MemoryRequest::default()).expect_err("adoption failures remain containment errors");
        assert!(matches!(reason, OutputError::Containment(_)));
        assert!(reason.to_string().contains("would not take the child"), "{reason}");
    }

    #[test]
    fn public_output_does_not_discard_an_explicit_memory_ceiling() {
        let request = MemoryRequest {
            calibrating: false,
            meter: true,
            limit: Some(1),
        };
        let bounded = output_with(Command::new("scripted-child"), request, |command, forwarded| {
            assert_eq!(command.get_program(), "scripted-child");
            assert_eq!(forwarded.meter, request.meter);
            assert_eq!(forwarded.limit, Some(1));
            Err(PlatformError::new_static(Situation::Refused, "one-byte memory ceiling refused"))
        })
        .expect_err("the scripted preparation failure must be returned");
        let OutputError::Containment(reason) = bounded else {
            panic!("preparation failures must retain their containment classification");
        };
        assert_eq!(reason.situation(), Situation::Refused);
        assert_eq!(reason.to_string(), "one-byte memory ceiling refused");
    }

    #[test]
    fn terminate_returns_a_sweep_error_after_reaping_the_leader() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt as _;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt as _;

        let calls = std::cell::RefCell::new(Vec::new());
        let mut reaped = false;
        let error = terminate_leader_with(
            &mut reaped,
            |reaped| {
                let killed = kill_with(
                    reaped,
                    || {
                        calls.borrow_mut().push("sweep");
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "scripted sweep failure"))
                    },
                    |reaped| {
                        assert!(!*reaped, "the leader must reserve its id through cleanup");
                        calls.borrow_mut().push("kill");
                        Ok(())
                    },
                );
                calls.borrow_mut().push("release");
                killed
            },
            |reaped| {
                calls.borrow_mut().push("wait");
                assert!(!*reaped, "the leader must only be reaped once");
                *reaped = true;
                Ok(ExitStatus::from_raw(0))
            },
        )
        .expect_err("a failed boundary sweep is returned after reaping");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "scripted sweep failure");
        assert_eq!(calls.into_inner(), ["sweep", "kill", "release", "wait"]);
        assert!(reaped, "a sweep failure must not leave the leader unreaped");
    }

    #[cfg(unix)]
    #[test]
    fn prepared_backoff_propagates_interrupt_window_reopening_failure() {
        let prepared = prepare(no_op_command(), MemoryRequest::default()).expect("preparation opens a window");
        let _window = faults::arm(faults::Fault::Window);
        let reason = prepared
            .backoff(Duration::ZERO)
            .expect_err("failed window reopening must return an error");
        assert!(reason.to_string().contains("being interrupted"), "{reason}");
    }

    #[test]
    fn unproven_cleanup_preserves_primary_failure_without_retrying_termination() {
        for unproven in [false, true] {
            let mut subtree = captured_no_op_subtree();
            subtree.output_cleanup_unproven = unproven;
            let _wait = faults::arm(faults::Fault::OutputWait);
            let _terminate = faults::arm(faults::Fault::Terminate);
            let reason = subtree.wait_with_output().expect_err("output wait errors propagate");
            assert!(
                reason.to_string().contains(if unproven {
                    "output wait failed"
                } else {
                    "subtree termination failed"
                }),
                "{reason}"
            );
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn output_wait_propagates_observation_failure_instead_of_panicking() {
        let mut subtree = captured_no_op_subtree();
        let _status = faults::arm(faults::Fault::TryWait);
        let reason = wait_for_output(&mut subtree).expect_err("observation failure propagates through output waiting");
        assert!(reason.to_string().contains("child status failed"), "{reason}");
    }

    #[test]
    fn output_capture_propagates_each_reader_start_and_join_failure() {
        for failing_stream in ["stdout-start", "stdout-read", "stderr-read", "stderr-start-with-stdout-read"] {
            let subtree = captured_no_op_subtree();
            let reason = subtree
                .wait_with_output_using(
                    |pipe| {
                        drop(pipe);
                        if failing_stream == "stdout-start" {
                            return Err(io::Error::other("stdout start failed"));
                        }
                        if matches!(failing_stream, "stdout-read" | "stderr-start-with-stdout-read") {
                            return Ok(Some(OutputReader {
                                thread: thread::spawn(|| Err(io::Error::other("stdout read failed"))),
                                bytes: Arc::new(Mutex::new(Vec::new())),
                                retaining: Arc::new(AtomicBool::new(true)),
                            }));
                        }
                        output_reader(Some(io::empty()), "campaign-stdout")
                    },
                    |pipe| {
                        drop(pipe);
                        if failing_stream == "stderr-start-with-stdout-read" {
                            return Err(io::Error::other("stderr start failed"));
                        }
                        if failing_stream == "stderr-read" {
                            return Ok(Some(OutputReader {
                                thread: thread::spawn(|| Err(io::Error::other("stderr read failed"))),
                                bytes: Arc::new(Mutex::new(Vec::new())),
                                retaining: Arc::new(AtomicBool::new(true)),
                            }));
                        }
                        output_reader(Some(io::empty()), "campaign-stderr")
                    },
                )
                .expect_err("every reader failure returns an error instead of panicking");
            let expected = if failing_stream == "stdout-start" {
                "stdout start failed"
            } else if failing_stream == "stderr-read" {
                "stderr read failed"
            } else {
                "stdout read failed"
            };
            assert!(reason.to_string().contains(expected), "{reason}");
        }
    }

    #[test]
    fn reaping_preserves_wait_failure_precedence_and_cleanup_failure() {
        let status = no_op_command().status().expect("the helper exits successfully");
        for (wait_failed, kill_failed) in [(true, false), (false, true), (true, true)] {
            let wait = if wait_failed {
                Err(io::Error::other("wait failed"))
            } else {
                Ok(status)
            };
            let kill = if kill_failed {
                Err(io::Error::other("kill failed"))
            } else {
                Ok(())
            };
            let reason = reaped_after_cleanup(wait, kill).expect_err("either error propagates");
            assert_eq!(reason.to_string(), if wait_failed { "wait failed" } else { "kill failed" });
        }
        assert_eq!(
            reaped_after_cleanup(Ok(status), Ok(())).expect("successful cleanup returns the status"),
            status
        );
    }

    #[cfg(windows)]
    #[test]
    fn failed_sweep_of_an_exited_leader_marks_cleanup_unproven() {
        let mut subtree = captured_no_op_subtree();
        subtree
            .child
            .as_mut()
            .expect("the leader is owned")
            .wait()
            .expect("the helper exits");
        let _sweep = faults::arm(faults::Fault::Sweep);
        let reason = subtree.observe().expect_err("the exited leader's sweep failure propagates");
        assert!(reason.to_string().contains("subtree sweep failed"), "{reason}");
        assert!(
            subtree.output_cleanup_unproven,
            "failed sweeps cannot prove inherited pipes were released"
        );
    }

    fn captured_gated_subtree() -> (ProcessTree, tempfile::TempDir, std::net::TcpStream) {
        let work = testing::workdir("gamma-process-output-cleanup");
        let root = Utf8Path::from_path(work.path()).expect("the test-work path is UTF-8");
        let gate = root.join("gate");
        let listener = testing::listener();
        let address = listener.local_addr().expect("bound address");
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command
            .args([
                testing::directive(format!("connect:{address}")),
                testing::directive(format!("wait:{gate}")),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let subtree = ProcessTree::adopt(spawned).expect("adoption");
        let connection = testing::accepted(&listener);
        (subtree, work, connection)
    }

    #[test]
    fn stderr_reader_start_failure_cleans_up_and_preserves_its_reason() {
        let (subtree, _work, connection) = captured_gated_subtree();
        let _armed = faults::arm(faults::Fault::StderrReader);

        let reason = subtree.wait_with_output().expect_err("the stderr reader fault is reported");

        assert!(reason.to_string().contains("stderr reader creation failed"), "{reason}");
        testing::assert_closed(connection);
    }

    #[test]
    fn stderr_reader_start_failure_reports_cleanup_failure_first() {
        let subtree = captured_no_op_subtree();
        let _reader = faults::arm(faults::Fault::StderrReader);
        let _cleanup = faults::arm(faults::Fault::Terminate);

        let reason = subtree.wait_with_output().expect_err("the cleanup fault is reported");

        assert!(reason.to_string().contains("subtree termination failed"), "{reason}");
    }

    #[test]
    fn output_wait_failure_cleans_up_and_preserves_its_reason() {
        let (subtree, _work, connection) = captured_gated_subtree();
        let _armed = faults::arm(faults::Fault::OutputWait);

        let reason = subtree.wait_with_output().expect_err("the output wait fault is reported");

        assert!(reason.to_string().contains("output wait failed"), "{reason}");
        testing::assert_closed(connection);
    }

    #[test]
    fn output_wait_failure_reports_cleanup_failure_first() {
        let subtree = captured_no_op_subtree();
        let _wait = faults::arm(faults::Fault::OutputWait);
        let _cleanup = faults::arm(faults::Fault::Terminate);

        let reason = subtree.wait_with_output().expect_err("the cleanup fault is reported");

        assert!(reason.to_string().contains("subtree termination failed"), "{reason}");
    }

    #[test]
    fn unproven_output_cleanup_discards_readers_without_retrying_cleanup() {
        let mut subtree = captured_no_op_subtree();
        subtree.output_cleanup_unproven = true;
        let _wait = faults::arm(faults::Fault::OutputWait);

        let reason = subtree.wait_with_output().expect_err("the output wait fault is reported");

        assert!(reason.to_string().contains("output wait failed"), "{reason}");
    }

    #[test]
    fn an_injected_sweep_failure_is_reported_without_waiting_for_a_child_exit() {
        let mut subtree = captured_no_op_subtree();
        let sweep = faults::arm(faults::Fault::Sweep);

        let reason = subtree.sweep(false).expect_err("the sweep fault is reported");

        assert!(reason.to_string().contains("subtree sweep failed"), "{reason}");
        drop(sweep);
        subtree.terminate().expect("the fixture is cleaned up");
    }

    #[cfg(not(unix))]
    #[test]
    fn a_child_status_failure_restores_the_child_for_cleanup() {
        let mut subtree = captured_no_op_subtree();
        let _status = faults::arm(faults::Fault::TryWait);

        let reason = subtree.observe().expect_err("the child status fault is reported");

        assert!(reason.to_string().contains("child status failed"), "{reason}");
        assert!(subtree.child.is_some(), "the failed status query lost the live child");
        subtree.terminate().expect("the restored child remains cleanable");
    }

    #[test]
    fn output_wait_propagates_observation_errors_instead_of_panicking() {
        let mut subtree = captured_no_op_subtree();
        subtree.terminate().expect("the fixture is reaped before observing it again");
        let error = wait_for_output(&mut subtree).expect_err("an already-reaped leader cannot be observed again");
        assert!(error.to_string().contains("already reaped"), "{error}");
    }

    #[test]
    fn termination_reports_only_an_armed_fault_and_still_finishes_cleanup() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        let status = subtree
            .terminate()
            .expect("an unarmed termination succeeds")
            .expect("this call reaps the leader");

        assert!(!status.success(), "the sleeping child exited before termination reached it");
        assert!(subtree.released(), "termination retained its interrupt registration");

        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");
        let armed = faults::arm(faults::Fault::Terminate);

        let reason = subtree.terminate().expect_err("the armed termination fault is reported");

        assert!(reason.to_string().contains("failed as requested"), "{reason}");
        assert!(subtree.released(), "fault reporting retained the interrupt registration");
        let repeated = subtree.terminate();
        #[cfg(target_os = "macos")]
        assert_eq!(repeated.expect("cleanup already completed"), None);
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            repeated.expect_err("the leader was already reaped").to_string(),
            "the subtree leader was already reaped"
        );

        drop(armed);
    }

    /// The childless fixture stands for the state after the leader is reaped. The scripted callbacks
    /// drive the production failed-cleanup transition, and the repeated `terminate` call checks that
    /// unproven cleanup is not later reported as success.
    #[cfg(target_os = "macos")]
    #[test]
    fn termination_marks_a_failed_sweep_as_unproven_after_reaping() {
        let mut subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: None,
            output_cleanup_unproven: false,
            group: None,
            slot: None,
        };
        let actions = RefCell::new(Vec::new());
        let killed = kill_with_observation(
            || {
                actions.borrow_mut().push("observe");
                Ok(true)
            },
            |exited| {
                assert!(exited, "the scripted leader has exited but remains unreaped");
                actions.borrow_mut().push("sweep");
                Err(io::Error::other("subtree sweep failed as requested by a test"))
            },
            || {
                actions.borrow_mut().push("kill child");
                Ok(())
            },
        );

        let reason = subtree
            .finish_termination(killed, || {
                actions.borrow_mut().push("reap");
                Ok(())
            })
            .expect_err("a failed sweep must be reported after reaping");

        assert_eq!(reason.to_string(), "subtree sweep failed as requested by a test");
        assert!(subtree.released(), "the failed sweep retained its interrupt registration");
        assert!(subtree.output_cleanup_unproven, "the failed sweep was marked as complete");
        assert_eq!(actions.into_inner(), ["observe", "sweep", "kill child", "reap"]);
        assert_eq!(
            subtree.terminate().expect_err("cleanup remains unproven").to_string(),
            "the subtree leader was already reaped"
        );
    }

    /// Registration refusal must clean up the real child, not leave it unwatched.
    #[cfg(unix)]
    #[test]
    fn adoption_refuses_a_child_when_the_registry_refuses_registration() {
        testing::within(testing::WATCHDOG, "registration refusal cleans up the child", || {
            let mut command = Command::new(testing::helper_binary_path().as_std_path());
            let _ = command.args([testing::directive("sleep:30000"), testing::directive("exit:0")]);
            let prepared = prepare(command, MemoryRequest::default()).expect("containment");
            let spawned = prepared.spawn().expect("spawn");
            let pid = i32::try_from(spawned.id()).expect("pid fits");
            let _refuse = faults::arm(faults::Fault::Watch);

            let reason = ProcessTree::adopt(spawned).expect_err("the registration fault emulates exhaustion");

            assert!(reason.to_string().contains("could not be watched"), "{reason}");
            assert!(gone_soon(pid), "a refused adoption must still kill the child");
        });
    }

    /// This process's own registry is still usable, which is what the isolation above is worth.
    ///
    /// A window that opens and a slot that can be claimed are exactly the two things the two
    /// isolated tests would have taken away had they run here. Asserted from the shared process so
    /// that a future test which ruins the registry in place is caught by name rather than by
    /// whichever unrelated test the harness happened to schedule after it.
    #[cfg(unix)]
    #[test]
    fn the_shared_registry_is_left_usable_by_the_isolated_tests() {
        let holding = window().expect("no test may leave this process's registry interrupted");
        let owner = owned_group();
        let group = owner.group.expect("the unreaped leader pins its group");
        let slot = holding.watch(group).expect("no test may leave this process's registry full");

        interrupt::forget(slot, group);
        drop(holding);
    }

    /// A child id is converted into the group id `adopt` watches it under, or a reason is given
    /// when it does not fit — which cannot happen on a real Linux host, since no pid ever
    /// approaches `i32::MAX`, but the decision is still worth testing on its own.
    #[cfg(unix)]
    #[test]
    fn a_child_id_that_does_not_fit_a_process_group_id_is_refused() {
        let reason = group_id(u32::MAX).expect_err("u32::MAX never fits an i32");

        assert!(reason.to_string().contains("does not fit a process group id"), "{reason}");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_id_that_fits_becomes_its_own_group_id() {
        assert_eq!(group_id(1234).expect("1234 fits an i32"), 1234);
    }

    /// Once a reading exists, its peak and exhaustion are carried through unchanged.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_present_reading_is_reported_as_the_subtrees_usage() {
        let usage = usage_from_reading(Some((Some(4096), true)));

        assert_eq!(
            usage,
            MemoryUsage {
                peak: Some(4096),
                exhausted: true
            }
        );
    }

    /// No reading at all — no cgroup was ever created — reports the default, unmeasured usage.
    #[cfg(target_os = "linux")]
    #[test]
    fn no_reading_at_all_reports_the_default_usage() {
        assert_eq!(usage_from_reading(None), MemoryUsage::default());
    }

    /// Capturing a child drains both pipes while it runs rather than waiting on one before the other.
    ///
    /// The child fills stdout first and then stderr. A sequential implementation blocks reading
    /// stdout to end of file while the child blocks on a full stderr pipe, so the watchdog makes
    /// that deadlock a named failure rather than a hung suite.
    #[cfg(unix)]
    #[test]
    fn contained_output_drains_both_full_pipes_concurrently() {
        const INNER: &str = "GAMMA_PROCESS_OUTPUT_CHILD";
        const BYTES: usize = 256 * 1024;

        if env::var_os(INNER).is_some() {
            std::io::stdout().write_all(&vec![b'o'; BYTES]).expect("stdout");
            std::io::stderr().write_all(&vec![b'e'; BYTES]).expect("stderr");

            return;
        }

        let program = env::current_exe().expect("the test binary has a path");
        let mut command = Command::new(program);
        let _ = command
            .args([
                "--exact",
                "--nocapture",
                "process_tree::tests::contained_output_drains_both_full_pipes_concurrently",
            ])
            .env(INNER, "1");

        let captured = testing::within(testing::WATCHDOG, "contained output draining both full pipes", move || {
            output_bounded(command, MemoryRequest::default(), BYTES * 2, BYTES * 2).expect("capture")
        });

        assert!(captured.status.success(), "{:?}", captured.status);
        assert!(captured.stdout.len() >= BYTES);
        assert!(captured.stdout.windows(1024).any(|window| window == [b'o'; 1024]));
        assert!(captured.stderr.len() >= BYTES);
        assert!(captured.stderr.windows(1024).any(|window| window == [b'e'; 1024]));
    }

    /// Descendants are swept before capture waits for inherited output handles to close.
    #[test]
    fn contained_output_does_not_wait_for_a_descendant_holding_its_pipes() {
        let mut command = Command::new(testing::helper_binary_path().as_std_path());
        let _ = command.args([testing::directive("spawn:sleep:10000"), testing::directive("exit:0")]);
        let started = Instant::now();

        let captured = output(command, MemoryRequest::default()).expect("capture");
        let elapsed = started.elapsed();

        assert!(captured.status.success(), "{:?}", captured.status);
        assert!(
            elapsed < Duration::from_secs(5),
            "capture waited for a descendant that should have been swept: {elapsed:?}"
        );
    }

    /// A spawn failure retains the operating system's original error kind.
    #[test]
    fn contained_output_preserves_spawn_errors() {
        let sandbox = testing::workdir("gamma-missing-output-program");
        let command = Command::new(sandbox.path().join("not-there"));

        let reason = output(command, MemoryRequest::default()).expect_err("the missing program cannot start");

        assert!(
            matches!(reason, OutputError::Io(ref cause) if cause.kind() == io::ErrorKind::NotFound),
            "expected a not-found spawn error"
        );
    }

    /// Both contained-output error variants preserve their source and display text.
    #[test]
    fn contained_output_errors_preserve_their_causes() {
        let containment = OutputError::from(PlatformError::new_static(Situation::Refused, "containment failed"));
        assert_eq!(containment.to_string(), "containment failed");
        assert!(containment.source().is_some());

        let io = OutputError::from(io::Error::other("stream failed"));
        assert_eq!(io.to_string(), "stream failed");
        assert!(io.source().is_some());
    }

    /// Each pipe is handed over once, and never handed over again once taken.
    #[test]
    fn stdout_and_stderr_pipes_are_taken_once_and_only_once() {
        let mut command = no_op_command();
        let _ = command.stdout(Stdio::piped()).stderr(Stdio::piped());

        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert!(subtree.take_stdout().is_some(), "a piped stdout must be handed over");
        assert!(
            subtree.take_stdout().is_none(),
            "a pipe already taken must not be handed over twice"
        );
        assert!(subtree.take_stderr().is_some(), "a piped stderr must be handed over");
        assert!(
            subtree.take_stderr().is_none(),
            "a pipe already taken must not be handed over twice"
        );

        let _reaped = subtree.terminate();
    }

    /// The test-only pid accessor reports the leader's real process id.
    #[cfg(unix)]
    #[test]
    fn id_reports_the_leaders_process_id() {
        let command = no_op_command();
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let expected = spawned.id();

        let mut subtree = ProcessTree::adopt(spawned).expect("adoption");

        assert_eq!(subtree.id(), expected);

        let _reaped = subtree.terminate();
    }

    /// Dropping the post-spawn state cannot leave its live child outside the lifecycle.
    #[cfg(unix)]
    #[test]
    fn an_unadopted_spawn_is_terminated_and_reaped_on_drop() {
        let mut command = Command::new("sleep");
        let _ = command.arg("30");
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let pid = i32::try_from(spawned.id()).expect("the child id fits a Unix pid");

        drop(spawned);

        assert!(gone_soon(pid), "the unadopted child survived its spawned-state owner");
    }

    /// A survivor is reported as not gone, rather than assumed gone once the poll loop runs out.
    #[cfg(unix)]
    #[test]
    fn gone_soon_reports_false_for_a_survivor() {
        // `sleep` directly, rather than a shell wrapping it, so there is exactly one process to
        // kill: a shell that does not exec-replace itself for its last simple command would leave
        // an orphaned survivor behind once only the shell's own pid is signalled.
        let mut command = Command::new("sleep");
        let _ = command.arg("30");

        let mut child = command.spawn().expect("spawn");
        let pid = i32::try_from(child.id()).expect("pid fits");

        assert!(!gone_soon(pid), "a process kept alive for the whole poll window was reported gone");

        let _killed = child.kill();
        let _reaped = child.wait();
    }

    /// A kill that races with natural exit has already achieved its cleanup goal.
    #[test]
    fn killing_an_exited_child_succeeds() {
        let mut child = no_op_command().spawn().expect("spawn");
        let _status = child.wait().expect("the child exits");

        kill_if_running(&mut child).expect("an exited child is no longer running");
    }

    /// `observe` reports the reap race it cannot recover from, and revokes what it must.
    ///
    /// The leader is reaped through the standard library's own path before `observe` is asked
    /// about it, which is exactly the race a concurrent reaper could win: the OS no longer
    /// considers the pid this process's child at all, so the real `waitid` call inside `observe`
    /// reports `ECHILD` for real. From that instant the pid and the group id it named are free, so
    /// what this asserts is not only the error but that nothing numeric survives it — a retained
    /// group or `Child` would let the drop below signal whatever took the id next.
    #[cfg(unix)]
    #[test]
    fn observe_reports_a_reap_race_rather_than_losing_the_leader() {
        let command = Command::new("true");
        let prepared = prepare(command, MemoryRequest::default()).expect("containment");
        let spawned = prepared.spawn().expect("spawn");
        let (mut child, guard) = spawned.into_parts();
        #[cfg(target_os = "linux")]
        let cgroup = guard.cgroup;
        #[cfg(not(target_os = "linux"))]
        drop(guard);
        let _status = child.wait().expect("the child exits almost immediately");

        // The child handle deliberately names a reaped child, but no reusable identity is ever
        // placed in the real effect registry: a separate unreaped leader pins this test capability.
        let owner = owned_group();
        let group = owner.group.expect("the unreaped leader pins its group");
        let spawning = interrupt::spawning();
        let slot = spawning.watch(group).expect("a free slot");
        let mut subtree = ProcessTree {
            #[cfg(target_os = "macos")]
            sampler: None,
            child: Some(child),
            output_cleanup_unproven: false,
            group: Some(group),
            slot: Some(slot),
            #[cfg(target_os = "linux")]
            cgroup,
            #[cfg(target_os = "linux")]
            metered: false,
        };

        let outcome = subtree.observe();

        assert!(outcome.is_err(), "{outcome:?}");
        assert!(subtree.released(), "a reaped-elsewhere subtree kept its interrupt registration");
        assert_eq!(
            interrupt::watched(slot),
            0,
            "an interrupt could still signal whatever took the reaped group id"
        );
        assert_eq!(subtree.group, None, "the stale numeric group capability was retained");

        // Immediate reuse, made deterministic: a different group takes the registration the
        // revocation just handed back. Neither the interrupt path nor the drop below may reach it.
        let replacement_owner = owned_group();
        let replacement = replacement_owner.group.expect("the replacement leader pins its group");
        let taken = spawning.watch(replacement).expect("a free slot");

        // The leader is gone, so every later lifecycle call has to say so rather than reach the
        // pid — which by now may belong to anyone.
        let again = subtree.terminate();

        assert!(again.is_err(), "{again:?}");

        drop(subtree);

        assert_eq!(
            interrupt::watched(taken),
            replacement,
            "cleanup after an external reap took the replacement group out of the interrupt registry"
        );

        interrupt::forget(taken, replacement);
    }
}
