// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Signalling a process group, and asking after one.
//!
//! A process group is how Unix says "this process and everything descended from it that has not
//! deliberately left". `std` has no way to signal one — [`std::process::Child::kill`] reaches the
//! one process it owns — so the group calls are made here and handed out as safe functions.

use core::mem::MaybeUninit;
use std::io;

/// Whether a child has exited, without reaping it.
///
/// `waitid` with `WNOWAIT` observes the exit while leaving the child as a zombie. Its pid and
/// process group therefore stay reserved until the caller has finished signalling that group and
/// explicitly reaps it with its [`std::process::Child`] handle.
///
/// # Errors
///
/// Returns the operating system's reason when the child cannot be observed. In particular, an
/// `ECHILD` means another waiter has already consumed the child, so callers must not assume its
/// numeric process-group id is still theirs.
pub fn exited(pid: u32) -> io::Result<bool> {
    exited_with_waitid(pid, |pid| {
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();

        // SAFETY: `info` points to writable storage for exactly one `siginfo_t`; `P_PID` and
        // `pid` ask only about the caller's child; and these flags observe an exit without
        // consuming it.
        let waited = unsafe { libc::waitid(libc::P_PID, pid, info.as_mut_ptr(), libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };

        if waited == -1 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: a successful `waitid` initializes the supplied `siginfo_t`. POSIX specifies a
        // zero `si_pid` when `WNOHANG` found no state change, which is the only field read here.
        let info = unsafe { info.assume_init() };
        // SAFETY: `info` was initialized by the successful `waitid` above, so its returned pid
        // can be read through libc's accessor.
        Ok(unsafe { info.si_pid() })
    })
}

fn exited_with_waitid(pid: u32, waitid: impl FnOnce(libc::id_t) -> io::Result<libc::pid_t>) -> io::Result<bool> {
    let pid =
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, reason = "libc id_t is u32 on the supported Linux mutation target, so converting a u32 cannot reach this error.", tag = "equivalent")]
        libc::id_t::try_from(pid).map_err(|_out_of_range| io::Error::new(io::ErrorKind::InvalidInput, "child pid does not fit waitid"))?;
    Ok(waitid(pid)? != 0)
}

/// Whether an observation failed because the caller has no matching child it can wait for.
///
/// `ECHILD` does not establish why no child can be waited for. A caller that previously owned a
/// matching child may interpret it as evidence that another waiter already reaped that child.
#[must_use]
pub fn is_no_child_to_wait_for(cause: &io::Error) -> bool {
    cause.raw_os_error() == Some(libc::ECHILD)
}

/// Kills every process in a group.
///
/// A group that has already exited is treated as successfully gone.
///
/// # Errors
///
/// Rejects identifiers less than or equal to one without making a system call. POSIX leaves
/// `killpg` undefined for those values, and Linux implements group one as the `kill(-1, signal)`
/// broadcast operation. Other errors are the operating system's reason the group could not be
/// signalled.
pub fn kill(group: i32) -> io::Result<()> {
    signal(group, libc::SIGKILL)
}

/// Requests suspension of every process in a group without ending it.
///
/// Success means the kernel accepted the signal request, not that every member is already
/// stopped. Callers must observe suspension separately before relying on a frozen group.
/// A stopped process can neither start a child nor reap one that has exited.
/// `SIGKILL` still ends a stopped process.
/// A group that has already exited is treated as successfully gone.
///
/// # Errors
///
/// As for [`kill`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn stop(group: i32) -> io::Result<()> {
    signal(group, libc::SIGSTOP)
}

/// Resumes every process in a group that [`stop`] stopped.
///
/// # Errors
///
/// As for [`kill`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn resume(group: i32) -> io::Result<()> {
    signal(group, libc::SIGCONT)
}

/// Stops one process without ending it.
///
/// While stopped, the process cannot reap its children, so their ids stay reserved. A process
/// that has already exited is treated as successfully gone.
///
/// # Errors
///
/// Rejects identifiers less than or equal to one without making a system call. Other errors are
/// the operating system's reason the process could not be signalled.
#[cfg(target_os = "macos")]
pub fn stop_process(pid: i32) -> io::Result<()> {
    signal_process(pid, libc::SIGSTOP)
}

/// Kills one process.
///
/// # Errors
///
/// As for [`stop_process`].
#[cfg(target_os = "macos")]
pub fn kill_process(pid: i32) -> io::Result<()> {
    signal_process(pid, libc::SIGKILL)
}

#[cfg(target_os = "macos")]
fn signal_process(pid: i32, number: libc::c_int) -> io::Result<()> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process identifiers must be greater than one",
        ));
    }

    // SAFETY: `kill` is handed two integers and dereferences no caller pointer, so no value of
    // `pid` or of the signal can make it read or write memory it should not. Rejecting values up
    // to one above keeps the call away from the broadcast and group forms. Whose process `pid`
    // names is a correctness obligation on the caller, not a soundness one.
    if unsafe { libc::kill(pid, number) } == 0 {
        return Ok(());
    }

    map_killpg_error(io::Error::last_os_error())
}

fn signal(group: i32, number: libc::c_int) -> io::Result<()> {
    signal_with(group, |group| {
        // SAFETY: `killpg` receives two integers and dereferences no caller pointer. The
        // group guard below avoids POSIX's undefined small-group values; signalling the
        // caller's intended group remains a correctness obligation on the caller.
        if unsafe { libc::killpg(group, number) } == 0 {
            return Ok(());
        }

        map_killpg_error(io::Error::last_os_error())
    })
}

fn signal_with(group: i32, signal: impl FnOnce(i32) -> io::Result<()>) -> io::Result<()> {
    if group <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process-group identifiers must be greater than one",
        ));
    }

    signal(group)
}

/// Kills a group after its leader has been observed exiting without being reaped.
///
/// macOS can return `EPERM` when the group contains only a zombie leader. The same error can
/// mean an inaccessible live member. Only a group listing containing exactly the observed,
/// unreaped leader proves the former case; every other result preserves the permission error.
/// The unreaped leader keeps the numeric group id tied to this subtree while it is inspected.
///
/// # Errors
///
/// Returns errors from [`kill`], including macOS `EPERM` unless the leader is the group's only
/// remaining member.
// #[gamma::skip(all, reason = "This adapter signals an actual unreaped process group; rejection and macOS permission policy remain mutation-tested through supplied signalling callbacks.", tag = "native-boundary")]
pub fn kill_after_exit(group: i32) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        kill_after_exit_with(group, kill, only_group_leader_is_listed)
    }

    #[cfg(not(target_os = "macos"))]
    {
        kill(group)
    }
}

#[cfg(target_os = "macos")]
fn kill_after_exit_with(
    group: i32,
    kill_group: impl FnOnce(i32) -> io::Result<()>,
    only_exited_leader: impl FnOnce(i32) -> bool,
) -> io::Result<()> {
    let killed = kill_group(group);

    if killed.as_ref().is_err_and(|cause| cause.raw_os_error() == Some(libc::EPERM)) && only_exited_leader(group) {
        Ok(())
    } else {
        killed
    }
}

/// Whether a macOS process group lists exactly its own leader as its sole member.
///
/// The snapshot only needs room to detect an additional member: a second member, or a sole member
/// with another pid, is rejected.
/// A failed or incomplete query also returns `false`. This says nothing about whether the leader
/// has exited; callers accepting `EPERM` must first observe that exit without reaping the leader.
#[cfg(target_os = "macos")]
#[must_use]
fn only_group_leader_is_listed(group: i32) -> bool {
    only_group_leader_is_listed_with(group, |group, members| {
        let bytes = libc::c_int::try_from(core::mem::size_of_val(members))
            .expect("the fixed member buffer is far smaller than the proc_listpgrppids byte-count limit");

        // SAFETY: `members` is writable pid_t storage, and `bytes` is derived from its exact
        // byte length. The kernel writes no more than this length and returns the number of pids
        // written.
        let listed = unsafe { libc::proc_listpgrppids(group, members.as_mut_ptr().cast(), bytes) };

        if listed < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(usize::try_from(listed).expect("the preceding branch rejected negative counts and macOS usize holds every c_int"))
        }
    })
}

#[cfg(target_os = "macos")]
fn only_group_leader_is_listed_with(group: i32, list_members: impl FnOnce(i32, &mut [libc::pid_t; 2]) -> io::Result<usize>) -> bool {
    let mut members = [0; 2];
    matches!(list_members(group, &mut members), Ok(1)) && members[0] == group
}

/// Treats an already-absent group as gone while preserving every other operating-system error.
fn map_killpg_error(cause: io::Error) -> io::Result<()> {
    if cause.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(cause)
    }
}

/// Whether a process with this id currently exists.
///
/// Test support for the process-tree tests in `cargo-gamma-process`, which need to watch a process
/// disappear. Signal zero is the POSIX spelling of "check, deliver nothing".
#[must_use]
pub fn exists(pid: i32) -> bool {
    // SAFETY: there is no memory-safety precondition to discharge — `kill` receives two integers
    // and dereferences no caller pointer, so every value of `pid` is a sound input. Given that,
    // signal zero delivers nothing and only performs the existence-and-permission check whose
    // answer is read back through the return value; a wrong pid can only answer about the wrong
    // process, which is a logic error rather than undefined behaviour.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The process group a process belongs to, or `None` if it could not be read.
///
/// The process-tree tests in `cargo-gamma-process` use it to assert that a contained child leads a
/// group of its own; on macOS, cleanup uses it to find descendants that lead groups of their own.
#[must_use]
pub fn group_of(pid: i32) -> Option<i32> {
    // SAFETY: there is no memory-safety precondition to discharge — `getpgid` receives one integer
    // and writes no caller memory, returning the group through its own value, so every value of
    // `pid` is a sound input. Because the result comes back in-band, failure is a plain `-1`, which
    // is checked below before the value is treated as a group id.
    let group = unsafe { libc::getpgid(pid) };

    // #[gamma::skip(relational.ge_to_gt, literal.int_increment, reason = "POSIX process-group ids are strictly positive and getpgid reports failure as -1, so zero can never distinguish these comparisons")]
    (group >= 0).then_some(group)
}

/// Raises `SIGINT` at this process.
///
/// Test support for the interrupt test in `cargo-gamma-process`, which has to be interrupted for real:
/// the thing under test is the signal handler [`super::interrupt`] installs, and nothing short of
/// an actual signal exercises it.
pub fn raise_interrupt() {
    // SAFETY: there is no memory-safety precondition to discharge — `raise` receives one integer
    // signal number and dereferences no caller pointer, so the call is sound whatever disposition
    // is installed. That the call may not return is a consequence of the disposition, which is the
    // very thing the interrupt test means to exercise: not returning is a control-flow outcome, not
    // unsoundness.
    let _raised = unsafe { libc::raise(libc::SIGINT) };
}

/// Raises `SIGQUIT` at this process.
///
/// Test support for the process-tree tests in `cargo-gamma-process`. Separate from
/// [`raise_interrupt`] rather than a signal number parameter, because these two exist to be
/// raised at the process running the test and that is not a thing to make general: `SIGQUIT` is
/// the terminal's *other* stop keystroke, and what the test asks is whether a run handles it or
/// dies of it and leaves its subtree behind.
///
/// Coverage excludes this helper because the uncaught signal terminates the subprocess before
/// instrumentation can flush its counters.
#[cfg_attr(coverage_nightly, coverage(off))]
// #[gamma::skip(fn_value.unit, reason = "This test-support helper raises a real terminating signal; observing its absence requires a subprocess, not an in-process test.", tag = "native-boundary")]
pub fn raise_quit() {
    // SAFETY: as for `raise_interrupt` — `raise` receives one integer signal number, dereferences
    // no caller pointer, and is sound whatever disposition is installed. That it may not return is
    // the outcome under test, not unsoundness.
    let _raised = unsafe { libc::raise(libc::SIGQUIT) };
}

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use core::time::Duration;
    use std::process::Command;
    use std::thread;
    use std::time::Instant;

    use super::*;

    #[test]
    fn checking_existence_does_not_signal_the_process() {
        let mut child = Command::new("sleep").arg("30").spawn().expect("spawn");
        let pid = i32::try_from(child.id()).expect("pid fits");

        assert!(exists(pid));

        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            assert!(
                child.try_wait().expect("status").is_none(),
                "the existence check delivered a signal"
            );
            thread::sleep(Duration::from_millis(5));
        }

        child.kill().expect("cleanup");
        let _status = child.wait().expect("reap");
    }

    /// A real group with a live member is killed outright, and a group that has already gone is
    /// treated as a success rather than an error — `ESRCH` is what the kernel reports for both "no
    /// such process" and "no such group", so a caller sweeping a group whose leader already exited
    /// must not be told that failed.
    #[test]
    fn killing_a_group_signals_it_once_and_treats_a_second_kill_as_already_gone() {
        use std::os::unix::process::CommandExt as _;

        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn a group leader");
        let group = i32::try_from(child.id()).expect("pid fits a group id");

        kill(group).expect("a live group can be killed");

        // A killed-but-unreaped leader is still a zombie, which `exists` still reports as present,
        // so it has to be reaped before the second kill can land on an empty group.
        let _status = child.wait().expect("reap");

        assert!(!exists(group), "the group's leader should have been reaped");

        kill(group).expect("a group that has already gone is reported as already gone, not an error");
    }

    /// A failure other than an absent group remains the real error rather than being reported as
    /// the "already gone" success reserved for `ESRCH`.
    #[test]
    fn a_killpg_permission_failure_is_preserved() {
        let error = map_killpg_error(io::Error::from_raw_os_error(libc::EPERM)).expect_err("a permission failure is not an absent group");

        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    /// A process id that is not this process's child cannot be observed for its exit, so the kernel
    /// reports `ECHILD` even though no competing waiter reaped it.
    #[test]
    fn observing_a_pid_that_is_not_this_process_own_child_fails() {
        // Pid 1 (init, or the container's own init process) is never this test's child.
        let error = exited(1).expect_err("pid 1 is not this process's child");

        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        assert!(is_no_child_to_wait_for(&error));
        assert!(!is_no_child_to_wait_for(&io::Error::from_raw_os_error(libc::EPERM)));
    }
}

/// Decision tests whose operating-system results are scripted, so they also run under Miri.
///
/// The process identifiers are arbitrary positive values: only whether a listed member equals the
/// leader matters.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod scripted_tests {
    use super::*;

    #[test]
    fn killing_a_non_group_identifier_is_rejected_without_signalling() {
        for group in [1, 0, -1, i32::MIN] {
            let error = signal_with(group, |group| panic!("the rejected group {group} must not reach signalling"))
                .expect_err("an identifier that is unsafe for killpg must be refused");

            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(error.to_string(), "process-group identifiers must be greater than one");
        }
    }

    #[test]
    fn killing_a_valid_group_passes_its_identifier_to_signalling_and_preserves_errors() {
        let error = signal_with(2, |group| {
            assert_eq!(group, 2);
            Err(io::Error::from_raw_os_error(libc::EPERM))
        })
        .expect_err("the scripted signal reports a permission failure");

        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[test]
    fn a_pending_waitid_result_is_not_an_exit() {
        let exited = exited_with_waitid(42, |pid| {
            assert_eq!(pid, 42);
            Ok(0)
        })
        .expect("the scripted waitid succeeds");

        assert!(!exited);
    }

    #[test]
    fn a_reported_waitid_pid_is_an_exit() {
        let exited = exited_with_waitid(42, |pid| {
            assert_eq!(pid, 42);
            Ok(42)
        })
        .expect("the scripted waitid succeeds");

        assert!(exited);
    }

    #[test]
    fn a_waitid_error_is_preserved() {
        let error = exited_with_waitid(42, |_pid| Err(io::Error::from_raw_os_error(libc::ECHILD)))
            .expect_err("the scripted waitid reports an externally reaped child");

        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_single_matching_member_proves_a_zombie_only_group() {
        let only_leader = only_group_leader_is_listed_with(42, |group, members| {
            assert_eq!(group, 42);
            *members = [42, 0];
            Ok(1)
        });
        let another_member = only_group_leader_is_listed_with(42, |_group, members| {
            *members = [42, 43];
            Ok(2)
        });
        let different_member = only_group_leader_is_listed_with(42, |_group, members| {
            *members = [43, 0];
            Ok(1)
        });

        assert!(only_leader);
        assert!(!another_member);
        assert!(!different_member);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_group_listing_does_not_hide_permission_denial() {
        let error = kill_after_exit_with(
            42,
            |_group| Err(io::Error::from_raw_os_error(libc::EPERM)),
            |group| only_group_leader_is_listed_with(group, |_group, _members| Err(io::Error::from_raw_os_error(libc::EIO))),
        )
        .expect_err("an inconclusive membership query must preserve EPERM");

        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_zombie_only_group_accepts_killpg_permission_denial() {
        kill_after_exit_with(
            42,
            |group| {
                assert_eq!(group, 42);
                Err(io::Error::from_raw_os_error(libc::EPERM))
            },
            |group| {
                only_group_leader_is_listed_with(group, |_group, members| {
                    *members = [42, 0];
                    Ok(1)
                })
            },
        )
        .expect("only the exited group leader remains");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_group_with_a_live_member_preserves_killpg_permission_denial() {
        let error = kill_after_exit_with(
            42,
            |_group| Err(io::Error::from_raw_os_error(libc::EPERM)),
            |group| {
                only_group_leader_is_listed_with(group, |_group, members| {
                    *members = [42, 43];
                    Ok(2)
                })
            },
        )
        .expect_err("another group member means EPERM cannot be dismissed");

        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }
}
