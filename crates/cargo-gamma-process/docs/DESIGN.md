# cargo-gamma-process — Design

> Status: **Implemented**.
> Crate name: `cargo-gamma-process`.

## Purpose

This crate provides cargo-gamma's bounded process-tree lifecycle: launch,
observation, memory accounting, interruption, and termination.

Killing only the process a run started is insufficient. A test can spawn a
server, database, or nested build that outlives its harness, retaining scratch
tree file locks that break the next run. Descendants can also inherit output
pipe handles, preventing consumers from observing end of file and leaving an
otherwise completed run hung before its verdict can be read. Containment
therefore covers the complete descendant tree.

## Boundaries

- Policy such as timeout and memory-limit calculation belongs in
  `cargo-gamma-lib`.
- Platform calls are isolated behind the safe interfaces in
  `cargo-gamma-unsafe`.
- Containment is independent of memory accounting. A Unix process group can be
  left with one unprivileged call. Every Windows launch therefore enters a job
  object, and every Linux launch attempts to enter a cgroup leaf whether or not
  anything is being measured; the memory request decides only whether that
  boundary's readings are reported. An unmetered Linux launch may fall back to
  its process group only when the host has no supported cgroup facility, after
  that host-wide limitation has been reported.
- When a per-launch cgroup is unavailable, Linux cleanup freezes the owned
  process group and discovers descendants through procfs parentage, terminating
  escaped descendants through retained process identities before returning
  capacity. This best-effort path requires readable procfs and Linux 5.1+
  `pidfd_send_signal`; discovery, stop, signal, and exit-confirmation failures
  remain cleanup errors. Success covers discovered identities whose ancestry
  remains visible; ancestry lost before or during discovery can hide an unseen
  branch without being reported as a discovery error.
  A failed listing still passes its retained, ownership-validated discoveries to
  cleanup before returning the error.
  Maintained ordinary tests control time and process effects in memory. Bounded
  private system proof used for this repair checks real worker lifetimes and
  unrelated-group ownership; it is not a permanent repository test target.
  A separate Linux cleanup owner protects the suspension interval from terminal
  termination. On interruption, discovery and new stops cease; known identities
  receive finite kill/resume attempts without further exit polling or sleeps,
  before the owner can release fatal signal responsibility. An in-flight kernel
  operation can still delay termination; no hard wall-clock guarantee is made.
- On Linux, a process tree's cgroup keeps its own interrupt registration for as
  long as the cgroup exists, covering descendants that leave the process group.
  Handing the process-group slot back when the leader is reaped does not retract
  it; dropping the cgroup does, after waiting for any handler sweep in flight.
- A command is prepared for launch exactly once, and the type system is what says
  so. Preparation appends a pre-exec step naming one specific boundary, and a
  command carrying two such steps cannot be launched correctly, so preparation
  consumes the command and yields a prepared launch that never hands the command
  back. There is no run-time refusal to bypass and no mark on the command for a
  caller to erase. Spawning consumes that prepared typestate: failure returns it
  with the operating-system error so the caller can classify a transient
  resource-related spawn failure, back off, and retry; permanent launch failures
  are propagated. Success yields a distinct bundle coupling the child to its
  boundary. Adoption consumes that bundle, so a successful launch cannot be
  reused to create an earlier sibling awaiting adoption; abandoning the bundle
  before adoption terminates and reaps the child.
- The contained `output` convenience mirrors `Command::output`: it disconnects
  stdin and captures stdout and stderr. Both pipes are drained concurrently
  while the child runs, avoiding pipe-capacity deadlocks. When the leader exits,
  descendants are swept before their inherited pipe handles are drained to end
  of file. Failures to terminate the process group, Linux cgroup, or Windows
  job are propagated after the leader is reaped. A direct child-kill failure is
  ignored only when an immediate status observation proves that the child has
  already exited. Reap errors take precedence over leader-kill errors, which
  take precedence over surrounding group or boundary sweep errors. Within a
  Linux sweep, failure of the cgroup kill takes precedence over process-group
  failure because the cgroup is the boundary that also reaches descendants
  that called `setsid`. If subsequent cleanup cannot prove that descendants
  released their pipe handles, its failure takes precedence over an earlier
  output setup or observation failure. A failure from an output reader already
  started likewise takes precedence over failure to start the other reader.
  Reader threads are detached rather than joined indefinitely only when
  explicit lifecycle state says cleanup could not prove inherited pipe
  handles were closed. Before detachment, capture is disabled and retained
  bytes are released; a surviving descendant may keep the bounded drain
  blocked, but it cannot keep growing an ownerless output buffer.
- On macOS, both observation and direct termination check the leader's exit
  without reaping it before sweeping the group. If a running leader exits during
  a failed sweep, termination briefly rechecks the exit a bounded number of
  times before retrying the exited-leader path. That path accepts `EPERM` only
  after checking that the observed, unreaped leader is the group's sole
  remaining member. The kernel can return this error for that zombie-only group,
  but an inaccessible live member or an inconclusive group query leaves cleanup
  unproven. A sweep of a running leader still reports the error. If observation
  finds that the leader was already reaped elsewhere, numeric group and child
  capabilities are revoked before direct termination can signal them. The owner
  must not reap the leader concurrently through its numeric PID: doing so can
  free that ID between observation and sweep, and no process-group signal can
  then prove it still names this subtree. A non-`ECHILD` observation error still
  attempts a running-leader group sweep and direct child termination, then
  reports the observation error if the direct kill succeeded. `terminate`
  returns the leader's exit status when it reaps the child. On macOS, repeating
  it after proven cleanup succeeds without a status; an external reap or failed
  cleanup still reports an error because descendants may remain.
- On Windows, each child receives a dedicated job. If an enclosing job refuses
  nested assignment, the spawn is rejected: an inherited job does not provide a
  handle through which this process can later terminate the child's descendants.
  Failure to create a job is likewise a refusal rather than a degraded launch.
- Sealed containment retains descendants across `setsid`/`setpgid` and inherited
  process-group/session changes. Linux cgroups are not a hostile same-credential
  sandbox: code with writable delegated-cgroup interfaces can deliberately migrate
  out of the leaf. A host that
  offers no sealed boundary at all silently uses best-effort process-group
  containment for an unmetered launch; absence of a warning does not establish
  that the launch was sealed. A host that can seal but fails one launch refuses
  that launch.
- An observation that finds the leader already reaped elsewhere revokes the
  numeric capabilities naming it — the retained child handle and the stored
  process-group id — after sweeping the non-numeric containment capability: the
  cgroup directory on Linux or job handle on Windows. That boundary can still be
  proven to reach this run's descendants after numeric identities may have been
  reused. A failure of that final boundary sweep is included in the observation
  error while the observation failure retains precedence.
- The `fault-injection` feature is test-only infrastructure. It exposes every
  lifecycle fault available to this crate's unit tests, including capture,
  observation, cleanup, and Windows job failures, so dependent-crate tests do
  not see a smaller fault vocabulary.
- Contained `output` and `wait_with_output` retain a stdout prefix of at most
  64 MiB and a stderr tail of at most 64 KiB. Explicit bounded variants allow
  callers to select smaller or larger finite byte limits. Both readers keep
  draining beyond their retention limits, then return a failure. The original
  exit status and bounded diagnostic output remain available through
  `OutputError::captured_output`, and truncated stdout is never returned as
  successful JSON. The bounded wait API retains its I/O-result shape; callers
  convert its error into `OutputError` to use the same recovery operation.
  The concrete overflow leaf is private. Debug output reports status and retained
  byte counts; the display message previews at most the final 1 KiB of stderr
  before lossy UTF-8 decoding, marking any omitted prefix. Structured recovery
  retains both buffers unchanged.
- Cleanup tests observe EOF on a helper-owned readiness connection, rather than
  inferring termination from the absence of a delayed file write. Fault guards
  own distinct arming tokens. The native helper is the package's Cargo build
  script executable. It records its exact path for the tests, which never
  compile it lazily or depend on a shared helper cache. There is no separate
  helper package or installed binary.
- Before observation, termination, or drop reaps a Unix leader, registry release
  clears its slot and waits for any sweep already holding its extracted identity
  to finish. Slot removal alone does not permit numeric-identity reuse.
- Tests that need a capability the host may not have are marked ignored and fail
  when asked for by name on a host that cannot supply it, rather than returning
  early and reporting a pass. Tests that spend process-wide state which cannot be
  restored — the interrupt registry's interrupted flag — run in a subprocess of
  their own. Registry saturation is exercised only with fake effects in the unsafe
  adapter; adoption refusal uses a thread-local registration fault, never fabricated
  identifiers in the real interrupt registry.
- The crate forbids unsafe code.

Replaceable typestate, capture, and fault-injection mechanics are recorded in
the [implementation guide](IMPLEMENTATION.md).

Containment is active from the child's first instruction so descendants cannot
escape during a launch-time gap. Linux moves the child into its cgroup between
fork and exec. Windows normally creates the child suspended, assigns it to its
dedicated job, and resumes it only after assignment succeeds. This boundary
also owns memory accounting because it observes the complete tree rather than
only its leader; kernel-enforced cgroup or job limits cannot be reconstructed
reliably from a post-exit peak.

macOS offers no kernel boundary for a process tree's memory. There, a measuring
launch is accounted by sampling: every 10 ms the boundary sums the physical
footprint of every process in the launch's process group and of every process
descended from one by parentage, records the peak, and, when enforcing, sweeps
them as soon as the sum passes the ceiling. This bound is soft. A runaway can
overshoot by its growth rate times the interval, and a descendant that leaves
the group and outlives its parent is not counted. Support is
therefore reported as sampled rather than kernel-enforced. The motivating
incident, the alternatives measured, and the overshoot figures are recorded in
the [macOS memory design](MACOS_MEMORY.md).

## Stability

The crate is published only as an implementation dependency of cargo-gamma and
does not promise a stable downstream API. Its rustdoc is hidden, and its
hand-written README warns downstream users not to depend on it.
