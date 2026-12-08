# cargo-gamma-unsafe — Design

> Status: **Implemented**.
> Crate name: `cargo-gamma-unsafe`.

## Purpose

This crate contains the operating-system calls cargo-gamma cannot express
safely through the standard library, exposed through safe interfaces.

Process-subtree termination and memory containment have no safe standard
library equivalents; the unsafe code here is required for platform capability,
not performance. Concentrating those calls in this crate lets the rest of the
workspace use `#![forbid(unsafe_code)]`, turning the boundary from a review
convention into a property checked by the compiler on every build.
`cargo-gamma-rt` is the sole exception because it is injected into the subject
crate's dependency graph and must remain dependency-free.

## Boundaries

- User-home fallback reads the real Unix user's account record or the Windows
  current-process token's profile directory without consulting `HOME` or
  `USERPROFILE`. The configuration guard applies the child's environment
  precedence first; native lookup is used only when those values are absent or
  empty, without borrowing the parent's different environment or changing it.
  Unix lookup copies a NUL-terminated home from a checked slice of its owned
  scratch buffer, never dereferencing the returned record pointer. Native
  error codes and buffer-growth failures remain explicit; supplied lookup
  results cover those paths without changing process credentials. Ordinary
  tests supply retry, error, absence and returned bytes; only `system-tests`
  queries the real account/profile database and requires a provisioned user
  home. The library's existing `system-tests` feature forwards this boundary.
  Windows first queries the required profile length rather than choosing an
  initial capacity. Supplied responses verify exact UTF-16 path copying without
  its terminating NUL, buffer resizing, and immediate propagation of non-buffer
  errors; a failed lookup is not retried until a watchdog terminates it.
  Scripted buffer/error tests remain enabled under Miri; only the real
  account/profile smoke test is ignored there.
- Unix process groups and Windows job objects provide process-tree control.
  Unix group identifiers less than or equal to one are rejected because
  `killpg` reserves them for special or undefined behavior. On macOS, a group
  sweep after a non-reaping observation of the leader's exit accepts `EPERM`
  only when a process-group query finds that leader as its sole remaining member:
  the kernel also returns it for this zombie-only group. A live or uninspectable
  member preserves the error. The private implementation predicate
  `only_group_leader_is_listed` returns false on query failure and does not
  itself establish that the leader has exited. Darwin's `getpgid` cannot query
  a zombie leader even while this listing still contains it. A sweep of a
  running leader still reports `EPERM`;
  group containment remains best-effort
  where descendants can change credentials or leave the group.
- Linux cgroups and Windows job objects provide process-tree memory limits.
  macOS has no such boundary. This crate exposes only the readings a
  supervisor needs to sample one: the members of a process group and the
  children of a process (`proc_listpids`), and each member's physical footprint
  (`proc_pid_rusage`). A member that exits between the two calls is reported
  as gone, not as an error. The sampling policy lives in
  `cargo-gamma-process`; see its
  [macOS memory design](../../cargo-gamma-process/docs/MACOS_MEMORY.md).
  For cleanup, it can also stop or resume a group and stop or kill a single
  process, so that a supervisor can freeze a tree before ending it.
- On Linux, terminal interrupts kill both the process group and the cgroup, so
  descendants that create a new session or process group remain reachable.
  This covers accidental process-group/session escape, not hostile same-credential
  migration through writable cgroup interfaces; it is not a security sandbox.
- Process-group release clears registration and quiesces any sweep holding an
  extracted identity before the leader may be reaped and its numeric identity reused.
- Spawn windows and interrupt sweeps share cleanup ownership. Only the final owner
  may accept fatal responsibility, after all group and cgroup effects finish.
  A handler never waits for another owner: that owner may be the thread it interrupted.
- Cgroup registration is owned by the `Cgroup` it watches and discharged by that
  cgroup's own `Drop`, wherever it has been moved to; the release waits for any
  signal-handler sweep still using the kill descriptor before the owning file
  closes it. A safe caller has no way to release it late, twice, or not at all.
- Linux controller delegation moves only cargo-gamma itself and refuses a
  cgroup shared with any other process.
- Policy and limit calculation remain in `cargo-gamma-lib`; this crate only
  reports and applies platform capabilities. For example, choosing a memory
  ceiling is testable arithmetic in `cargo-gamma-lib`; this crate answers only
  what the host can enforce and applies the requested value.
- Unsafe blocks are concentrated here, documented, and hidden behind
  invariants that callers can satisfy safely.
- Fallible platform boundaries return a structured `PlatformError` carrying a
  `Situation` — unsupported host, refused operation, or interrupted run — and a
  captured backtrace, so callers classify failures without parsing messages.
  The compatible `Into<String>` constructors accept dynamic and non-static
  borrowed messages; explicit static-message constructors avoid allocating for
  diagnostics embedded in the program.
- Replaceable registry, cgroup, job-backend, and fault-injection mechanics are
  recorded in the [implementation guide](IMPLEMENTATION.md).

## Process-group test isolation

Invalid process-group identifiers are tested through the same rejection path
as production, with the signalling syscall injected. A rejected identifier must
never reach that syscall. In particular, a mutation that admits group `1` would
otherwise make Linux's `killpg(1, SIGKILL)` broadcast to every permitted process,
including the mutation-testing supervisor and CI runner; process-tree containment
does not restrict which unrelated processes a signal can reach.

The scripted guard tests remain mutation-tested and also run under Miri.
Native acceptance still signals a real, freshly spawned process group and
verifies both termination and the already-gone result.

## Mutation coverage boundary

The exhaustive mutation gate still requires every retained mutant to be killed.
It does not claim that every native adapter is mutation-covered. Site-specific
`gamma::skip` comments identify native boundaries that cannot be exercised by the
current owned seams: process-global registry wiring and capability discovery,
the never-returning background worker, credential reads, and actual
signal-handler writes. Reasons and tags distinguish these from
equivalent mutations and measured no-progress timeouts.

Callbacks inject failures at selected native cgroup setup and cleanup operations
while retaining ordinary ownership and production cleanup. The reaper's single-iteration
driver checks that a completed scan cannot clear work scheduled during that
scan. These callbacks retain real owning files and production cleanup rather than
fabricating descriptors or signalling test process identifiers. Existing native
acceptance, Miri-compatible policy tests, and Loom ownership models remain; they
provide different evidence, not proof that excluded native mutations would be
killed.

## Concurrency model execution

The dedicated Loom target exposes each signal-registry and cgroup model as
an independent test. Models retain exhaustive exploration and fresh state per
execution; the runner can execute them concurrently and report their durations
separately. Each model has two actors: the model's main thread and one worker,
without an extra observer thread adding scheduler interleavings. The model
registry has one process-group slot and one cgroup slot:
each scenario registers at most one of each. Native tests retain the production
registry capacity and multi-slot cases. Witnesses observed only after joining
workers use worker return values rather than additional modeled locks or
atomics. Mid-operation lifetime and cleanup-order witnesses remain shared and
modeled. Models assert the returned signals, slot identities, and ownership
state as well as their race invariants.
Standard `Arc` owns each fixture until both actors finish; its reference-count
implementation is not part of the production registry protocol. Shared
protocol atomics and cross-actor lifetime observations remain Loom-controlled.

Cgroup registration and release use the same owning-file path in production
and deterministic tests. A cgroup retains the exact registry that accepted its
descriptor; `Drop` clears that registration and waits for in-flight sweeps before
closing the file. Tests can supply an isolated registry with recording killers
and saturate descriptor slots without signalling unrelated processes. A scripted
release test and a Loom model check that a sweep never writes after close/reuse.
The cgroup also retains its exact reaper state and wake callback. Owning-creation
tests inject configuration and open refusals before active publication; owning
drop tests verify deregistration and rescheduling after removal failure against
an isolated reaper.

## Portability

Unix and Windows implementations are selected with target-specific
dependencies. Unsupported hosts report the missing capability rather than
silently substituting weaker semantics.

## Stability

The crate is published only as an implementation dependency of cargo-gamma. Its
rustdoc is hidden, and its hand-written README warns downstream users not to
depend on its unstable Rust API.
