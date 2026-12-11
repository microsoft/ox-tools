// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Holding a child and everything it spawns inside a Windows job object.
//!
//! A job object is how Windows says "this process and everything descended from it", and it is
//! also where the memory accounting lives: the same object that can kill the subtree can carry a
//! limit for it and report what it reached. Neither is reachable from `std`, so both are made here
//! through Win32 and handed out as safe methods.

#[cfg(test)]
use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::mem;
use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::process::{Child, Command};
use std::sync::{Mutex, Once};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_JOB_MEMORY,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectAssociateCompletionPortInformation, JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_JOB_MEMORY_LIMIT;
use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

#[cfg(test)]
use crate::native_faults::{self, NativeCall};

#[cfg(test)]
#[path = "../tests/support/job_watchdog.rs"]
mod job_watchdog;
#[cfg(test)]
#[path = "../tests/support/job_child.rs"]
mod test_child;

/// The fallible Win32 operations used by the release and job algorithms.
///
/// Production and tests run the same algorithms. Tests replace only this dependency with scripted
/// calls or individual injected native failures.
trait NativeCalls {
    fn thread_snapshot(&self) -> HANDLE;
    fn first_thread(&self, snapshot: HANDLE, entry: &mut THREADENTRY32) -> bool;
    fn next_thread(&self, snapshot: HANDLE, entry: &mut THREADENTRY32) -> bool;
    fn open_thread(&self, thread: u32) -> HANDLE;
    fn resume_thread(&self, thread: HANDLE) -> u32;
    fn create_job(&self) -> HANDLE;
    fn create_completion_port(&self) -> HANDLE;
    fn associate_completion_port(&self, job: HANDLE, association: &mut JOBOBJECT_ASSOCIATE_COMPLETION_PORT) -> bool;
    fn configure_job(&self, job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool;
    fn assign_process(&self, job: HANDLE, process: HANDLE) -> bool;
    fn query_accounting(&self, job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool;
    fn completion_status(&self, completion: HANDLE, message: &mut u32, key: &mut usize, overlapped: &mut *mut OVERLAPPED) -> bool;
    fn terminate_job(&self, job: HANDLE) -> bool;
    fn close_job(&self, job: HANDLE);
    fn close_completion_port(&self, completion: HANDLE);
}

struct SystemCalls;

const THREAD_SNAPSHOT_FLAGS: u32 = TH32CS_SNAPTHREAD;
const SNAPSHOT_PROCESS_ID: u32 = 0;
const INHERIT_THREAD_HANDLE: i32 = 0;
const COMPLETION_KEY: usize = 0;
const COMPLETION_CONCURRENCY: u32 = 1;

const fn thread_identifier(thread: u32) -> u32 {
    thread
}

impl NativeCalls for SystemCalls {
    fn thread_snapshot(&self) -> HANDLE {
        // SAFETY: the arguments are a flag word and a process id, and no caller memory is touched.
        // #[gamma::skip(all, tag = "native-boundary", reason = "Windows accepts reserved or irrelevant flag/process-id bits for a thread-only system snapshot, so altered arguments are not reliably observable across supported Windows versions")]
        unsafe { CreateToolhelp32Snapshot(THREAD_SNAPSHOT_FLAGS, SNAPSHOT_PROCESS_ID) }
    }

    fn first_thread(&self, snapshot: HANDLE, entry: &mut THREADENTRY32) -> bool {
        // SAFETY: the kernel validates the handle, and `entry` is writable and declares its
        // initialized structure size.
        win32_succeeded(unsafe { Thread32First(snapshot, core::ptr::from_mut(entry)) })
    }

    // #[gamma::skip(fn_value.bool_true, reason = "claiming the snapshot always has another entry makes enumeration repeat past its end forever")]
    fn next_thread(&self, snapshot: HANDLE, entry: &mut THREADENTRY32) -> bool {
        // SAFETY: the kernel validates the handle, and `entry` remains writable and correctly
        // sized for the enumeration API.
        win32_succeeded(unsafe { Thread32Next(snapshot, core::ptr::from_mut(entry)) })
    }

    fn open_thread(&self, thread: u32) -> HANDLE {
        // SAFETY: the arguments are an access mask, an inheritance flag and a thread identifier.
        // #[gamma::skip(all, tag = "native-boundary", reason = "nonzero BOOL encodings all request inheritance and Windows may normalize them identically, while inheriting this short-lived internal handle is not observable because no child is spawned before it closes")]
        unsafe { OpenThread(THREAD_SUSPEND_RESUME, INHERIT_THREAD_HANDLE, thread_identifier(thread)) }
    }

    // #[gamma::skip(all, tag = "timeout", reason = "returning without calling ResumeThread reports a still-suspended child as released, so its owner waits for a process that can never run")]
    fn resume_thread(&self, thread: HANDLE) -> u32 {
        // SAFETY: the handle was opened with `THREAD_SUSPEND_RESUME`.
        unsafe { ResumeThread(thread) }
    }

    fn create_job(&self) -> HANDLE {
        // SAFETY: null arguments request an unnamed job with default security.
        unsafe { CreateJobObjectW(core::ptr::null(), core::ptr::null()) }
    }

    fn create_completion_port(&self) -> HANDLE {
        // SAFETY: these documented sentinel arguments request a new completion port.
        // #[gamma::skip(all, tag = "native-boundary", reason = "the completion key is ignored when creating a fresh port, and Windows may normalize supported concurrency hints without exposing the chosen scheduler policy")]
        unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, core::ptr::null_mut(), COMPLETION_KEY, COMPLETION_CONCURRENCY) }
    }

    fn associate_completion_port(&self, job: HANDLE, association: &mut JOBOBJECT_ASSOCIATE_COMPLETION_PORT) -> bool {
        // SAFETY: the information class matches the initialized structure and its exact size.
        win32_succeeded(unsafe {
            SetInformationJobObject(
                job,
                JobObjectAssociateCompletionPortInformation,
                core::ptr::from_mut(association).cast::<c_void>(),
                u32::try_from(size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>())
                    .expect("the Win32 information structure size always fits in u32"),
            )
        })
    }

    fn configure_job(&self, job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool {
        // SAFETY: the information class matches the initialized structure and its exact size.
        win32_succeeded(unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                core::ptr::from_mut(limits).cast::<c_void>(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .expect("the Win32 information structure size always fits in u32"),
            )
        })
    }

    fn assign_process(&self, job: HANDLE, process: HANDLE) -> bool {
        // SAFETY: the kernel validates both handle values; this call passes no caller-owned
        // buffers or pointers.
        win32_succeeded(unsafe { AssignProcessToJobObject(job, process.cast::<c_void>()) })
    }

    fn query_accounting(&self, job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool {
        // SAFETY: the information class matches the writable structure and its exact size.
        win32_succeeded(unsafe {
            QueryInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                core::ptr::from_mut(limits).cast::<c_void>(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .expect("the Win32 information structure size always fits in u32"),
                core::ptr::null_mut(),
            )
        })
    }

    // #[gamma::skip(all, tag = "timeout", reason = "claiming an empty queue produced a message loops forever; decrementing zero waits forever, while a one-millisecond wait at every high-volume poll exceeded the four-minute mutation budget without changing any result")]
    fn completion_status(&self, completion: HANDLE, message: &mut u32, key: &mut usize, overlapped: &mut *mut OVERLAPPED) -> bool {
        // SAFETY: the completion port is live, output references are writable, and the zero timeout
        // makes the operation non-blocking.
        unsafe { GetQueuedCompletionStatus(completion, message, key, overlapped, 0) != 0 }
    }

    // #[gamma::skip(fn_value.bool_true, reason = "reporting termination without calling the kernel leaves the child alive while its owner waits to reap it")]
    fn terminate_job(&self, job: HANDLE) -> bool {
        // SAFETY: `job` is a live job handle and the exit code is an arbitrary payload.
        win32_succeeded(unsafe { TerminateJobObject(job, u32::from(true)) })
    }

    fn close_job(&self, job: HANDLE) {
        // SAFETY: the job owner relinquishes this live handle exactly once and never uses it again.
        let _closed = unsafe { CloseHandle(job) };
    }

    fn close_completion_port(&self, completion: HANDLE) {
        // SAFETY: the completion-port owner relinquishes this live handle exactly once.
        let _closed = unsafe { CloseHandle(completion) };
    }
}

const fn win32_succeeded(result: i32) -> bool {
    result != 0
}

/// Converts a public byte limit to the native job-object field width.
///
/// The error exists only for a 32-bit Windows target receiving a limit above its address space;
/// supported CI targets are 64-bit, so that platform-width adapter cannot be driven there.
#[cfg_attr(coverage_nightly, coverage(off))]
fn native_limit(limit: u64) -> Option<usize> {
    #[cfg(test)]
    if let Some(convert) = NATIVE_LIMIT_CONVERSION.get() {
        return convert(limit);
    }
    usize::try_from(limit).ok()
}

/// Installs a public byte limit into the target-width Win32 structure.
///
/// The refusal branch is reachable only on 32-bit Windows with a limit larger than its address
/// space. The 64-bit CI targets exercise the installed policy through the kernel-facing tests.
#[cfg_attr(coverage_nightly, coverage(off))]
fn install_memory_limit(limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION, limit: u64) -> Option<()> {
    let limit = native_limit(limit)?;
    limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
    limits.JobMemoryLimit = limit;
    Some(())
}

#[cfg(test)]
/// Test backend that delegates native calls, injects requested failures, and records selected arguments.
struct FaultInjectingCalls;

#[cfg(test)]
type NativeLimitConversion = fn(u64) -> Option<usize>;

#[cfg(test)]
thread_local! {
    static NATIVE_LIMIT_CONVERSION: Cell<Option<NativeLimitConversion>> = const { Cell::new(None) };
    static NATIVE_LIMIT_CONVERSION_CALLS: Cell<usize> = const { Cell::new(0) };
    static LAST_OPEN_THREAD_REQUEST: Cell<Option<u32>> = const { Cell::new(None) };
    static TERMINATED_JOBS: RefCell<Vec<HANDLE>> = const { RefCell::new(Vec::new()) };
    static CLOSED_JOBS: RefCell<Vec<HANDLE>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
impl NativeCalls for FaultInjectingCalls {
    fn thread_snapshot(&self) -> HANDLE {
        if let Some(result) = release_script::snapshot() {
            return result;
        }
        if native_faults::fired(NativeCall::Snapshot) {
            INVALID_HANDLE_VALUE
        } else {
            SystemCalls.thread_snapshot()
        }
    }

    fn first_thread(&self, snapshot: HANDLE, entry: &mut THREADENTRY32) -> bool {
        if let Some(result) = release_script::first(entry) {
            return result;
        }
        !native_faults::fired(NativeCall::ThreadEnumeration) && SystemCalls.first_thread(snapshot, entry)
    }

    fn next_thread(&self, snapshot: HANDLE, entry: &mut THREADENTRY32) -> bool {
        if let Some(result) = release_script::next() {
            return result;
        }
        SystemCalls.next_thread(snapshot, entry)
    }

    fn open_thread(&self, thread: u32) -> HANDLE {
        if let Some(result) = release_script::open(thread) {
            return result;
        }
        LAST_OPEN_THREAD_REQUEST.set(Some(thread));
        if native_faults::fired(NativeCall::OpenThread) {
            core::ptr::null_mut()
        } else {
            SystemCalls.open_thread(thread)
        }
    }

    fn resume_thread(&self, thread: HANDLE) -> u32 {
        if let Some(result) = release_script::resume() {
            return result;
        }
        if native_faults::fired(NativeCall::ResumeThread) {
            u32::MAX
        } else {
            SystemCalls.resume_thread(thread)
        }
    }

    fn create_job(&self) -> HANDLE {
        if job_creation_script::call(job_creation_script::Call::CreateJob) {
            return job_creation_script::JOB;
        }
        if native_faults::fired(NativeCall::CreateJob) {
            core::ptr::null_mut()
        } else {
            SystemCalls.create_job()
        }
    }

    fn create_completion_port(&self) -> HANDLE {
        if job_creation_script::call(job_creation_script::Call::CreateCompletionPort) {
            return job_creation_script::COMPLETION;
        }
        if native_faults::fired(NativeCall::CompletionPort) {
            core::ptr::null_mut()
        } else {
            SystemCalls.create_completion_port()
        }
    }

    fn associate_completion_port(&self, job: HANDLE, association: &mut JOBOBJECT_ASSOCIATE_COMPLETION_PORT) -> bool {
        if job_creation_script::call(job_creation_script::Call::Associate(
            job,
            association.CompletionPort,
            association.CompletionKey as usize,
        )) {
            return true;
        }
        !native_faults::fired(NativeCall::AssociatePort) && SystemCalls.associate_completion_port(job, association)
    }

    fn configure_job(&self, job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool {
        if job_creation_script::call(job_creation_script::Call::Configure(
            job,
            limits.BasicLimitInformation.LimitFlags,
            limits.JobMemoryLimit,
        )) {
            return true;
        }
        !native_faults::fired(NativeCall::ConfigureJob) && SystemCalls.configure_job(job, limits)
    }

    fn assign_process(&self, job: HANDLE, process: HANDLE) -> bool {
        !native_faults::fired(NativeCall::AssignProcess) && SystemCalls.assign_process(job, process)
    }

    fn query_accounting(&self, job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool {
        !native_faults::fired(NativeCall::QueryAccounting) && SystemCalls.query_accounting(job, limits)
    }

    fn completion_status(&self, completion: HANDLE, message: &mut u32, key: &mut usize, overlapped: &mut *mut OVERLAPPED) -> bool {
        if native_faults::fired(NativeCall::MemoryLimitMessage) {
            *message = JOB_OBJECT_MSG_JOB_MEMORY_LIMIT;
            true
        } else {
            !native_faults::fired(NativeCall::CompletionStatus) && SystemCalls.completion_status(completion, message, key, overlapped)
        }
    }

    fn terminate_job(&self, job: HANDLE) -> bool {
        TERMINATED_JOBS.with_borrow_mut(|calls| calls.push(job));
        !native_faults::fired(NativeCall::TerminateJob) && SystemCalls.terminate_job(job)
    }

    fn close_job(&self, job: HANDLE) {
        if job_creation_script::call(job_creation_script::Call::CloseJob(job)) {
            return;
        }
        CLOSED_JOBS.with_borrow_mut(|calls| calls.push(job));
        SystemCalls.close_job(job);
    }

    fn close_completion_port(&self, completion: HANDLE) {
        if !job_creation_script::call(job_creation_script::Call::CloseCompletionPort(completion)) {
            SystemCalls.close_completion_port(completion);
        }
    }
}

#[cfg(test)]
mod release_script {
    use std::os::windows::io::IntoRawHandle as _;

    use super::*;

    const PROCESS: u32 = 234;
    const THREAD: u32 = 456;

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum Call {
        Snapshot,
        First,
        Next,
        Open(u32),
        Resume,
    }

    struct Script {
        snapshot: Option<OwnedHandle>,
        thread: Option<OwnedHandle>,
        fail_enumeration: bool,
        calls: Vec<Call>,
    }

    thread_local! {
        static SCRIPT: RefCell<Option<Script>> = const { RefCell::new(None) };
    }

    struct ClearScript;

    impl Drop for ClearScript {
        fn drop(&mut self) {
            let _ = SCRIPT.take();
        }
    }

    fn call<T>(operation: Call, run: impl FnOnce(&mut Script) -> T) -> Option<T> {
        SCRIPT.with_borrow_mut(|slot| {
            let script = slot.as_mut()?;
            script.calls.push(operation);
            Some(run(script))
        })
    }

    pub(super) fn snapshot() -> Option<HANDLE> {
        call(Call::Snapshot, |script| {
            script
                .snapshot
                .take()
                .expect("the release algorithm acquires one snapshot")
                .into_raw_handle()
        })
    }

    pub(super) fn first(entry: &mut THREADENTRY32) -> Option<bool> {
        call(Call::First, |script| {
            if script.fail_enumeration {
                return false;
            }
            entry.th32OwnerProcessID = PROCESS;
            entry.th32ThreadID = THREAD;
            true
        })
    }

    pub(super) fn next() -> Option<bool> {
        call(Call::Next, |_| false)
    }

    pub(super) fn open(thread: u32) -> Option<HANDLE> {
        call(Call::Open(thread), |script| {
            script.thread.take().map_or_else(core::ptr::null_mut, OwnedHandle::into_raw_handle)
        })
    }

    pub(super) fn resume() -> Option<u32> {
        call(Call::Resume, |_| u32::MAX)
    }

    pub(super) fn run(snapshot: OwnedHandle, thread: Option<OwnedHandle>, fault: NativeCall, check_peers: impl FnOnce()) {
        assert!(SCRIPT.with_borrow(Option::is_none), "release scripts cannot nest");
        let _clear = ClearScript;
        let _previous = SCRIPT.replace(Some(Script {
            snapshot: Some(snapshot),
            thread,
            fail_enumeration: matches!(fault, NativeCall::ThreadEnumeration),
            calls: Vec::new(),
        }));

        let released = release(PROCESS);
        // Check before dropping the script: a resource never acquired by release must not appear
        // closed merely because the test subsequently drops the unused writer.
        check_peers();
        assert!(!released, "{fault:?} must fail release");
        let expected: &[Call] = match fault {
            NativeCall::ThreadEnumeration => &[Call::Snapshot, Call::First],
            NativeCall::OpenThread => &[Call::Snapshot, Call::First, Call::Open(THREAD)],
            NativeCall::ResumeThread => &[Call::Snapshot, Call::First, Call::Open(THREAD), Call::Resume],
            _ => panic!("unexpected scripted release fault: {fault:?}"),
        };
        SCRIPT.with_borrow(|slot| assert_eq!(slot.as_ref().unwrap().calls, expected, "{fault:?}"));
    }
}

#[cfg(not(test))]
static NATIVE_CALLS: SystemCalls = SystemCalls;
#[cfg(test)]
static NATIVE_CALLS: FaultInjectingCalls = FaultInjectingCalls;

/// Prevents this process and the children that inherit its error mode from opening system dialogs.
///
/// A command-line supervisor cannot answer modal UI. Native faults and loader failures must become
/// exit statuses the waiting thread can observe; otherwise one missing DLL holds the whole run
/// behind a window that may not even be visible in CI. Windows recommends setting
/// `SEM_FAILCRITICALERRORS` at process startup for this reason. The other two flags cover fault and
/// file-open dialogs from test executables, while preserving every mode bit the caller already set.
pub fn suppress_error_dialogs() {
    static ONCE: Once = Once::new();

    ONCE.call_once(|| {
        // SAFETY: this reads the process-wide integer flag word without accessing Rust memory.
        let inherited = unsafe { GetErrorMode() };

        // SAFETY: existing bits are preserved, and `Once` makes this process-wide mutation
        // race-free.
        let _previous = unsafe { SetErrorMode(inherited | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX) };
    });
}

/// Marks a command as one whose child starts suspended.
///
/// The flag is added to whatever the standard library sets for its own reasons rather than
/// replacing it, so nothing about how the child is otherwise started changes.
pub fn start_suspended(command: &mut Command) {
    use std::os::windows::process::CommandExt as _;

    let _ = command.creation_flags(CREATE_SUSPENDED);
}

/// Lets a child created suspended start running.
///
/// A process created suspended has exactly one thread and has executed nothing, so the single
/// thread the snapshot reports for it is the one to resume. The snapshot covers every thread
/// on the machine, which is why the owning process is checked; the child cannot be confused
/// with anything else, since its id cannot be reused while this run still holds it open.
#[must_use]
// #[gamma::skip(fn_value.bool_true, reason = "reporting release without resuming the child's only thread leaves its owner waiting indefinitely for a process that cannot run")]
pub fn release(process: u32) -> bool {
    let snapshot = thread_snapshot();

    // #[gamma::skip(cond.always_false, reason = "letting either Win32 failure sentinel reach OwnedHandle::from_raw_handle would violate that unsafe constructor's live-handle precondition, so the mutant cannot be observed safely")]
    if !valid_snapshot(snapshot) {
        return false;
    }

    // SAFETY: the handle was just returned by `CreateToolhelp32Snapshot` and is neither null
    // nor the invalid sentinel, and ownership of it is not held anywhere else. Wrapping it
    // here is what closes it once, on every path out of this function.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };

    snapshot_thread(&snapshot, process).is_some_and(resume)
}

/// Takes the thread snapshot [`release`] scans.
fn thread_snapshot() -> HANDLE {
    NATIVE_CALLS.thread_snapshot()
}

fn valid_snapshot(snapshot: HANDLE) -> bool {
    !snapshot.is_null() && snapshot != INVALID_HANDLE_VALUE
}

/// The id of the one thread a suspended child has, if the snapshot still lists it.
fn snapshot_thread(snapshot: &OwnedHandle, process: u32) -> Option<u32> {
    main_thread(
        process,
        |entry| NATIVE_CALLS.first_thread(snapshot.as_raw_handle(), entry),
        |entry| NATIVE_CALLS.next_thread(snapshot.as_raw_handle(), entry),
    )
}

fn main_thread(
    process: u32,
    first: impl FnOnce(&mut THREADENTRY32) -> bool,
    mut next: impl FnMut(&mut THREADENTRY32) -> bool,
) -> Option<u32> {
    let mut entry = THREADENTRY32 {
        // The API rejects an entry whose declared size is not its own, which is how it tells
        // the versions of this structure apart.
        dwSize: u32::try_from(size_of::<THREADENTRY32>()).expect("the Win32 thread-entry structure size always fits in u32"),
        ..Default::default()
    };

    let mut found = first(&mut entry);

    while found {
        if let Some(thread) = thread_owned_by(&entry, process) {
            return Some(thread);
        }

        // #[gamma::skip(stmt.delete_assign, reason = "not advancing the thread snapshot repeats the first unrelated entry forever")]
        found = next(&mut entry);
    }

    // #[gamma::skip(option.none_to_some, reason = "the default thread id is zero, which Win32 never assigns; attempting to open it also reports release failure, so the public result remains false")]
    None
}

const fn thread_owned_by(entry: &THREADENTRY32, process: u32) -> Option<u32> {
    if entry.th32OwnerProcessID == process {
        Some(entry.th32ThreadID)
    } else {
        None
    }
}

/// Resumes one thread, reporting whether it actually came out of suspension.
// #[gamma::skip(fn_value.bool_true, reason = "reporting success without opening and resuming the thread leaves the suspended child alive forever")]
fn resume(thread: u32) -> bool {
    let handle = open_thread(thread);

    // #[gamma::skip(cond.always_false, reason = "letting a null OpenThread result reach OwnedHandle::from_raw_handle would violate that unsafe constructor's live-handle precondition, so the mutant cannot be observed safely")]
    if !valid_handle(handle) {
        // #[gamma::skip(literal.bool_flip, reason = "reporting a failed OpenThread as success leaves the child suspended while its owner waits indefinitely")]
        return false;
    }

    // SAFETY: the handle was just returned by `OpenThread` and is not null, and nothing else
    // owns it, so this is what closes it exactly once when the function returns.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };

    // #[gamma::skip(call.replace_with_default, call_result.default, tag = "timeout", reason = "defaulting the suspension count either skips ResumeThread or reports success on its failure, leaving suspended children waiting forever; campaign logs 4175 and 4212")]
    previous_suspension_count(&handle) != u32::MAX
}

/// Opens the child's one thread for resumption.
fn open_thread(thread: u32) -> HANDLE {
    NATIVE_CALLS.open_thread(thread_identifier(thread))
}

fn valid_handle(handle: HANDLE) -> bool {
    !handle.is_null()
}

/// Brings one thread out of suspension, reporting `u32::MAX` when it stayed suspended.
///
/// The handle is still owned by the caller, so the failure a test injects here leaves it to be
/// closed on the way out exactly as a real failure would.
// #[gamma::skip(all, tag = "timeout", reason = "replacing the ResumeThread call with a count reports success without releasing the child, so the owner waits indefinitely")]
fn previous_suspension_count(handle: &OwnedHandle) -> u32 {
    NATIVE_CALLS.resume_thread(handle.as_raw_handle())
}

/// A Windows job object holding one child and everything it goes on to spawn.
#[derive(Debug)]
pub struct Job {
    /// The job handle, closed when this is dropped.
    handle: HANDLE,

    /// The completion port that reports a rejected job-memory commit, when a limit needs one.
    completion: Option<CompletionPort>,

    /// The aggregate committed memory the job was limited to, when it was limited at all.
    limit: Option<u64>,

    /// Whether the completion port has reported the job-memory limit for this job.
    ///
    /// Reading a completion port consumes its messages, so retaining this answer makes repeated
    /// [`Self::usage`] calls agree. The mutex also keeps concurrent readers from stealing the
    /// one message that proves the limit was hit from each other.
    memory_limit_hit: Mutex<bool>,
}

// SAFETY: a job handle is a kernel object reference with no thread affinity, and every use of
// it here goes through a Win32 call that is itself thread-safe.
unsafe impl Send for Job {}

// SAFETY: `HANDLE` is `!Sync` because of what a raw pointer may point at, not because of how the
// field holding it is used — `&Cell<u8>` is never mutated through the reference either and is
// emphatically not `Sync`. The premise that carries this impl is the one above: the pointee is a
// kernel object whose operations are internally synchronized, and shared use of a `Job` is confined
// to `&self` methods — `assign`, `usage` and `terminate` — each of which passes the handle to such
// a call and writes only to locals, except for `memory_limit_hit`, which is protected by its
// mutex. Two threads calling them at once therefore race inside the kernel, which is where that
// race is defined and resolved, or through that mutex.
unsafe impl Sync for Job {}

impl Job {
    /// Creates a job, configured before any process is put in it.
    ///
    /// The limit is installed here rather than after [`Self::assign`] because a job whose limit
    /// arrives second is a job the child spent its first instants outside of, and the test this
    /// exists to bound is exactly the one that allocates immediately.
    #[must_use]
    pub fn create(limit: Option<u64>) -> Option<Self> {
        let handle = create_job_object();

        // #[gamma::skip(cond.always_false, reason = "a null job handle is rejected again by the mandatory configuration call below, so both paths return None and no live handle exists to preserve")]
        if !valid_handle(handle) {
            return None;
        }

        let completion = if limit.is_some() {
            let completion = create_completion_port();

            if !valid_handle(completion) {
                NATIVE_CALLS.close_job(handle);

                return None;
            }

            Some(CompletionPort(completion))
        } else {
            None
        };
        let job = Self {
            handle,
            completion,
            limit,
            memory_limit_hit: Mutex::new(false),
        };
        if let Some(completion) = job.completion.as_ref() {
            let mut association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: core::ptr::null_mut(),
                CompletionPort: completion.as_raw_handle(),
            };

            if !associate_completion_port(job.handle, &mut association) {
                return None;
            }
        }

        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            // SAFETY: the structure is plain old data whose every field is an integer, and it
            // is fully overwritten below except for the reserved fields, which the API expects
            // to be zero.
            unsafe { mem::zeroed() };

        // Everything in the job dies when the last handle to it closes, which covers the run
        // being killed itself: the handle goes with the process, and the subtree with it.
        //
        // Native faults must terminate rather than open Windows Error Reporting UI. Mutants are
        // expected to reach invalid states, especially in unsafe code; a modal crash dialog would
        // hold the child open indefinitely and make the mutation run look like the process that
        // crashed. Windows implements this job flag by setting SEM_NOGPFAULTERRORBOX on each member.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;

        if let Some(limit) = limit {
            // The job-wide limit is the one worth having: a per-process limit would let a test
            // that spawns helpers reach any total it liked, which is the shape of runaway
            // allocation this is here to stop.
            install_memory_limit(&mut limits, limit)?;
        }

        if !configure_job(job.handle, &mut limits) {
            return None;
        }

        Some(job)
    }

    /// Puts a child in the job, before it has run.
    ///
    /// The child was created suspended by [`start_suspended`], so this happens between its
    /// creation and its first instruction: nothing it or anything it spawns allocates can have
    /// happened outside the job, and the ceiling the job carries is therefore in force for the
    /// whole of its life rather than for all of it but the beginning.
    #[must_use]
    pub fn assign(&self, child: &Child) -> bool {
        NATIVE_CALLS.assign_process(self.handle, child.as_raw_handle())
    }

    /// What the job accounted for, read once its processes have finished.
    ///
    /// A job whose limit fires refuses allocations rather than necessarily killing anything at
    /// once, so neither a non-zero exit status nor a high-water mark identifies the cause. The
    /// completion port reports `JOB_OBJECT_MSG_JOB_MEMORY_LIMIT` only when a process actually
    /// tries to pass the job's hard limit. Windows does not guarantee delivery of this particular
    /// notification, so a missing message is conservatively not classified as exhaustion.
    #[must_use]
    pub fn usage(&self) -> (Option<u64>, bool) {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            // SAFETY: the structure is plain old data whose every field is an integer, and the
            // call below either overwrites it entirely or is reported as having failed.
            unsafe { mem::zeroed() };
        let queried = NATIVE_CALLS.query_accounting(self.handle, &mut limits);

        let peak = queried.then(|| u64::try_from(limits.PeakJobMemoryUsed).ok()).flatten();
        let memory_limit_hit = self.limit.is_some_and(|_| self.memory_limit_was_hit());

        usage_from(self.limit, peak, memory_limit_hit)
    }

    /// Drains job messages until none is immediately available, retaining a memory-limit hit.
    fn memory_limit_was_hit(&self) -> bool {
        memory_limit_was_hit_with(
            self.completion.as_ref().map(CompletionPort::as_raw_handle),
            &self.memory_limit_hit,
            |completion, message, key, overlapped| NATIVE_CALLS.completion_status(completion, message, key, overlapped),
        )
    }

    /// Kills everything in the job.
    ///
    /// # Errors
    ///
    /// Returns the operating system's reason when the job could not be terminated.
    pub fn terminate(&self) -> io::Result<()> {
        terminate_with(self.handle, |job| NATIVE_CALLS.terminate_job(job), io::Error::last_os_error)
    }
}

fn terminate_with(job: HANDLE, terminate: impl FnOnce(HANDLE) -> bool, last_error: impl FnOnce() -> io::Error) -> io::Result<()> {
    if terminate(job) { Ok(()) } else { Err(last_error()) }
}

fn memory_limit_was_hit_with(
    completion: Option<HANDLE>,
    memory_limit_hit: &Mutex<bool>,
    mut completion_status: impl FnMut(HANDLE, &mut u32, &mut usize, &mut *mut OVERLAPPED) -> bool,
) -> bool {
    let Some(completion) = completion else {
        return false;
    };
    let mut hit = memory_limit_hit.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // #[gamma::skip(cond.always_false, reason = "once true, draining an already-empty non-blocking completion queue leaves the retained flag true and returns the same answer")]
    if *hit {
        return true;
    }

    loop {
        let (mut message, mut key, mut overlapped) = (u32::default(), usize::default(), core::ptr::null_mut());
        let received = completion_status(completion, &mut message, &mut key, &mut overlapped);

        // #[gamma::skip(all, tag = "timeout", reason = "continuing after a non-blocking completion-port read reports an empty queue spins forever")]
        if !received {
            break *hit;
        }
        if message == JOB_OBJECT_MSG_JOB_MEMORY_LIMIT {
            *hit = true;
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        NATIVE_CALLS.close_job(self.handle);
    }
}

/// Owns completion-port cleanup through the backend, including scripted synthetic handles.
#[derive(Debug)]
struct CompletionPort(HANDLE);

// SAFETY: the owned kernel handle has no thread affinity and can be closed on another thread.
unsafe impl Send for CompletionPort {}

// SAFETY: completion-port operations are kernel-synchronized and do not mutate this owned handle.
unsafe impl Sync for CompletionPort {}

impl std::os::windows::io::AsRawHandle for CompletionPort {
    fn as_raw_handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for CompletionPort {
    fn drop(&mut self) {
        NATIVE_CALLS.close_completion_port(self.0);
    }
}

/// Creates the job object itself.
///
/// Each native step of creation is a function of its own so that the arm taken when it fails can be
/// executed deliberately. Those arms are where a handle is leaked or a caller is handed a job that
/// was never configured, and on a healthy machine none of them ever runs.
fn create_job_object() -> HANDLE {
    NATIVE_CALLS.create_job()
}

/// Creates the completion port a memory ceiling reports violations through.
fn create_completion_port() -> HANDLE {
    NATIVE_CALLS.create_completion_port()
}

/// Points the job's notifications at the completion port created for it.
fn associate_completion_port(job: HANDLE, association: &mut JOBOBJECT_ASSOCIATE_COMPLETION_PORT) -> bool {
    NATIVE_CALLS.associate_completion_port(job, association)
}

/// Installs the job's policy flags and, when there is one, its memory ceiling.
fn configure_job(job: HANDLE, limits: &mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION) -> bool {
    NATIVE_CALLS.configure_job(job, limits)
}

/// Combines the independently queried peak and limit-violation evidence.
///
/// The peak remains useful for sizing later limits, but it is never proof that one stopped this
/// job. Only the kernel's job-memory-limit message can make `exhausted` true.
const fn usage_from(limit: Option<u64>, peak: Option<u64>, memory_limit_hit: bool) -> (Option<u64>, bool) {
    (peak, limit.is_some() && memory_limit_hit)
}

/// Whether a process is inside any job object at all.
///
/// `None` means the question could not be put to the operating system, which is not the same
/// answer as no. Exposed for containment diagnostics and tests; assignment itself is performed
/// through [`Job`].
#[must_use]
// #[gamma::skip(fn_value.none, reason = "this thin Child adapter needs a spawned process; owned query-result tests cover the None versus false contract", tag = "native")]
pub fn in_any_job(child: &Child) -> Option<bool> {
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;

    let handle = child.as_raw_handle().cast::<c_void>();
    let mut inside = i32::default();

    // SAFETY: the handle is the child's own process handle, which `Child` keeps open for as long
    // as it lives. A null job argument asks about any job at all rather than about a particular
    // one, and the final argument is a live `i32` the call writes through.
    let queried = unsafe { IsProcessInJob(handle, core::ptr::null_mut(), &raw mut inside) };

    // #[gamma::skip(call.replace_with_default, call_result.default, reason = "This thin native Child adapter requires a spawned process; deterministic tests cover the owned query-result policy.", tag = "native")]
    in_job_answer(&JobMembershipQuery { queried, inside })
}

struct JobMembershipQuery {
    queried: i32,
    inside: i32,
}

const fn in_job_answer(answer: &JobMembershipQuery) -> Option<bool> {
    if win32_succeeded(answer.queried) {
        Some(win32_succeeded(answer.inside))
    } else {
        None
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod job_creation_script;

#[cfg(all(test, not(miri)))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::process::{ExitStatus, Stdio};
    use std::sync::Arc;
    use std::{env, thread};

    use windows_sys::Win32::System::IO::PostQueuedCompletionStatus;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId, GetProcessHandleCount, TerminateThread};

    use super::job_creation_script::{COMPLETION, Call, JOB};
    use super::job_watchdog::{Watchdog, native_smoke_enabled};
    use super::test_child::TestChild;
    use super::*;

    #[test]
    fn survivor_snapshot_failure_refuses_release_without_a_child_process() {
        let _fault = native_faults::arm(NativeCall::Snapshot);
        assert!(!release(1));
        assert!(!native_faults::fired(NativeCall::Snapshot));
    }

    /// Allocation increment used by the job-memory-limit regression child.
    const JOB_LIMIT_REGRESSION_BLOCK: usize = 16 * 1024 * 1024;

    /// Shared calibration for handle-leak fault loops.
    ///
    /// One leaked handle per repetition exceeds the allowed process-wide drift by more than an
    /// order of magnitude. Warm-ups absorb lazy runtime and Win32 initialization before the
    /// baseline, while the small drift allowance tolerates unrelated harness handle activity. The
    /// limit is non-zero, fits a 32-bit `usize`, and enters every limited-job path without asking
    /// these tests to allocate memory.
    const HANDLE_LEAK_REPEATS: u32 = 200;
    const HANDLE_LEAK_WARMUPS: u32 = 8;
    const ALLOWED_HANDLE_DRIFT: u32 = 8;
    const FAULT_TEST_LIMIT: u64 = 1024 * 1024 * 1024;

    #[test]
    fn termination_preserves_the_requested_handle_and_exact_call_result() {
        let job = core::ptr::dangling_mut::<c_void>();
        let mut calls = Vec::new();
        terminate_with(
            job,
            |handle| {
                calls.push(handle);
                true
            },
            || panic!("a successful termination must not read the last OS error"),
        )
        .expect("the scripted termination succeeds");
        assert_eq!(calls, [job]);

        let mut errors = 0;
        let cause = terminate_with(
            job,
            |handle| {
                calls.push(handle);
                false
            },
            || {
                errors += 1;
                io::Error::from_raw_os_error(5)
            },
        )
        .expect_err("the scripted termination fails");
        assert_eq!(cause.raw_os_error(), Some(5));
        assert_eq!(calls, [job, job]);
        assert_eq!(errors, 1);
    }

    #[test]
    fn job_termination_and_drop_dispatch_the_owned_handle_once() {
        let job = Job::create(None).expect("an independently owned empty job");
        let handle = job.handle;
        TERMINATED_JOBS.with_borrow_mut(Vec::clear);
        job.terminate().expect("terminating an empty job succeeds");
        TERMINATED_JOBS.with_borrow(|calls| assert_eq!(*calls, [handle]));

        let _armed = native_faults::arm(NativeCall::TerminateJob);
        job.terminate().expect_err("the requested native failure must propagate");
        TERMINATED_JOBS.with_borrow(|calls| assert_eq!(*calls, [handle, handle]));
        assert!(
            !native_faults::fired(NativeCall::TerminateJob),
            "the call must consume the scripted failure"
        );

        CLOSED_JOBS.with_borrow_mut(Vec::clear);
        drop(job);
        CLOSED_JOBS.with_borrow(|calls| assert_eq!(*calls, [handle]));
    }

    #[test]
    fn survivor_native_word_width_refusals_propagate_through_job_creation() {
        struct Restore(Option<fn(u64) -> Option<usize>>, usize);
        impl Drop for Restore {
            fn drop(&mut self) {
                NATIVE_LIMIT_CONVERSION.set(self.0);
                NATIVE_LIMIT_CONVERSION_CALLS.set(self.1);
            }
        }
        fn native_32_bit_limit(limit: u64) -> Option<usize> {
            NATIVE_LIMIT_CONVERSION_CALLS.set(NATIVE_LIMIT_CONVERSION_CALLS.get() + 1);
            u32::try_from(limit).ok().and_then(|value| usize::try_from(value).ok())
        }
        let _restore = Restore(
            NATIVE_LIMIT_CONVERSION.replace(Some(native_32_bit_limit)),
            NATIVE_LIMIT_CONVERSION_CALLS.replace(0),
        );
        job_creation_script::run(
            [
                Call::CreateJob,
                Call::CreateCompletionPort,
                Call::Associate(JOB, COMPLETION, 0),
                Call::Configure(
                    JOB,
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_JOB_MEMORY,
                    64 * 1024 * 1024,
                ),
                Call::CloseJob(JOB),
                Call::CloseCompletionPort(COMPLETION),
                Call::CreateJob,
                Call::CreateCompletionPort,
                Call::Associate(JOB, COMPLETION, 0),
                Call::CloseJob(JOB),
                Call::CloseCompletionPort(COMPLETION),
            ],
            || {
                let supported = Job::create(Some(64 * 1024 * 1024)).unwrap();
                assert_eq!(NATIVE_LIMIT_CONVERSION_CALLS.get(), 1);
                drop(supported);
                assert!(Job::create(Some(u64::MAX)).is_none());
                assert_eq!(NATIVE_LIMIT_CONVERSION_CALLS.get(), 2);
            },
        );
    }

    #[test]
    fn native_memory_limits_preserve_exact_bytes_and_target_width_failures() {
        for limit in [0, 1, u64::from(u32::MAX), u64::MAX] {
            let expected = usize::try_from(limit).ok();
            assert_eq!(native_limit(limit), expected, "{limit}");
            // SAFETY: all fields of this Win32 information structure are integers, and zero is valid for each.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };
            assert_eq!(install_memory_limit(&mut limits, limit), expected.map(|_| ()), "{limit}");
            if let Some(expected) = expected {
                assert_eq!(limits.JobMemoryLimit, expected, "{limit}");
                assert_ne!(limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_JOB_MEMORY, 0);
            } else {
                assert_eq!(limits.JobMemoryLimit, 0);
            }
        }
    }

    #[test]
    fn resume_passes_the_exact_thread_identifier_to_the_native_adapter() {
        for thread in [1, 41, u32::MAX - 1] {
            let _fault = native_faults::arm(NativeCall::OpenThread);
            assert!(!resume(thread));
            assert_eq!(LAST_OPEN_THREAD_REQUEST.get(), Some(thread));
        }
    }

    #[test]
    fn snapshot_selection_preserves_the_matching_thread_id_after_unrelated_entries() {
        for selected in [1, 73, u32::MAX] {
            let mut advances = 0;
            let found = main_thread(
                41,
                |entry| {
                    assert_eq!(entry.dwSize as usize, size_of::<THREADENTRY32>());
                    entry.th32OwnerProcessID = 40;
                    entry.th32ThreadID = 5;
                    true
                },
                |entry| {
                    advances += 1;
                    assert_eq!(advances, 1, "stop enumerating as soon as the owner matches");
                    entry.th32OwnerProcessID = 41;
                    entry.th32ThreadID = selected;
                    true
                },
            );
            assert_eq!(found, Some(selected));
            assert_eq!(advances, 1);
        }
        assert_eq!(main_thread(41, |_| false, |_| panic!("empty snapshots cannot advance")), None);
        assert_eq!(
            main_thread(
                41,
                |entry| {
                    entry.th32OwnerProcessID = 40;
                    true
                },
                |_| false,
            ),
            None,
        );
    }

    #[test]
    fn completion_draining_returns_and_retains_the_actual_limit_hit() {
        for expected in [false, true] {
            let completion = core::ptr::dangling_mut::<c_void>();
            let hit = Mutex::new(false);
            let mut messages = std::collections::VecDeque::from([
                (true, 0),
                (true, if expected { JOB_OBJECT_MSG_JOB_MEMORY_LIMIT } else { 0 }),
                (false, 0),
            ]);
            let mut calls = 0;
            assert_eq!(
                memory_limit_was_hit_with(Some(completion), &hit, |handle, message, key, overlapped| {
                    assert_eq!(handle, completion);
                    assert_eq!((*message, *key, *overlapped), (0, 0, core::ptr::null_mut()));
                    calls += 1;
                    let (received, value) = messages.pop_front().expect("unexpected completion-status call");
                    *message = value;
                    received
                }),
                expected
            );
            assert_eq!(calls, 3);
            assert!(messages.is_empty());
            assert_eq!(*hit.lock().unwrap(), expected);
            let mut repeated_calls = 0;
            assert_eq!(
                memory_limit_was_hit_with(Some(completion), &hit, |handle, _, _, _| {
                    assert!(!expected, "a retained hit must not read the completion port again");
                    assert_eq!(handle, completion);
                    repeated_calls += 1;
                    assert_eq!(repeated_calls, 1, "an empty queue must stop the drain");
                    false
                }),
                expected
            );
            assert_eq!(repeated_calls, usize::from(!expected));
            assert!(!memory_limit_was_hit_with(None, &hit, |_, _, _, _| panic!(
                "no completion handle permits no native calls"
            )));
            assert_eq!(*hit.lock().unwrap(), expected);
        }
    }

    #[test]
    fn win32_boolean_results_distinguish_failure_from_every_success_value() {
        assert!(!win32_succeeded(0));
        assert!(win32_succeeded(1));
        assert!(win32_succeeded(-1));
    }

    #[test]
    fn native_call_constants_match_the_documented_win32_contract() {
        assert_eq!(THREAD_SNAPSHOT_FLAGS, TH32CS_SNAPTHREAD);
        assert_eq!(SNAPSHOT_PROCESS_ID, 0);
        assert_eq!(INHERIT_THREAD_HANDLE, 0);
        assert_eq!(COMPLETION_KEY, 0);
        assert_eq!(COMPLETION_CONCURRENCY, 1);
        assert_eq!(thread_identifier(0), 0);
        assert_eq!(thread_identifier(41), 41);
        assert_eq!(thread_identifier(u32::MAX), u32::MAX);
    }

    #[test]
    fn snapshot_validity_rejects_both_win32_failure_sentinels() {
        assert!(!valid_snapshot(core::ptr::null_mut()));
        assert!(!valid_snapshot(INVALID_HANDLE_VALUE));
        assert!(valid_snapshot(core::ptr::dangling_mut::<c_void>()));
    }

    #[test]
    fn ordinary_handle_validity_rejects_null_alone() {
        assert!(!valid_handle(core::ptr::null_mut()));
        assert!(valid_handle(INVALID_HANDLE_VALUE));
        assert!(valid_handle(core::ptr::dangling_mut::<c_void>()));
    }

    #[test]
    fn the_safe_open_thread_wrapper_preserves_the_requested_identifier() {
        // SAFETY: this takes no arguments and returns the calling thread's numeric identifier.
        let current = unsafe { GetCurrentThreadId() };
        LAST_OPEN_THREAD_REQUEST.set(None);
        let opened = open_thread(current);

        assert!(valid_handle(opened), "the wrapper must open the requested current thread");
        assert_eq!(LAST_OPEN_THREAD_REQUEST.get(), Some(current));

        // SAFETY: the successful call above returned this newly owned handle.
        drop(unsafe { OwnedHandle::from_raw_handle(opened) });
        assert!(!valid_handle(open_thread(u32::MAX)), "the wrapper must not redirect an invalid id");
    }

    #[test]
    fn thread_ownership_requires_the_exact_process_identifier() {
        let entry = THREADENTRY32 {
            th32OwnerProcessID: 41,
            th32ThreadID: 73,
            ..Default::default()
        };

        assert_eq!(thread_owned_by(&entry, 41), Some(73));
        assert_eq!(thread_owned_by(&entry, 40), None);
        assert_eq!(thread_owned_by(&entry, 42), None);
    }

    #[test]
    fn system_thread_calls_honor_the_win32_snapshot_contract() {
        let (send_id, receive_id) = std::sync::mpsc::sync_channel(0);
        let (send_release, await_release) = std::sync::mpsc::sync_channel(0);
        let sibling = thread::spawn(move || {
            // SAFETY: this returns the calling thread's identifier and takes no arguments.
            send_id.send(unsafe { GetCurrentThreadId() }).expect("report sibling id");
            let _released = await_release.recv();
        });
        let sibling_id = receive_id.recv().expect("the sibling is alive before the snapshot");
        // SAFETY: this returns the calling thread's identifier and takes no arguments.
        let current_id = unsafe { GetCurrentThreadId() };
        let snapshot = SystemCalls.thread_snapshot();

        assert!(valid_snapshot(snapshot), "the system thread snapshot can be taken");

        // SAFETY: the successful snapshot call above returned this newly owned handle.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = THREADENTRY32 {
            dwSize: u32::try_from(size_of::<THREADENTRY32>()).expect("the Win32 thread-entry structure size always fits in u32"),
            ..Default::default()
        };

        assert!(
            SystemCalls.first_thread(snapshot.as_raw_handle(), &mut entry),
            "a system-wide thread snapshot has a first entry"
        );

        let mut found_current = entry.th32ThreadID == current_id;
        let mut found_sibling = entry.th32ThreadID == sibling_id;
        while SystemCalls.next_thread(snapshot.as_raw_handle(), &mut entry) {
            found_current |= entry.th32ThreadID == current_id;
            found_sibling |= entry.th32ThreadID == sibling_id;
        }
        send_release.send(()).expect("release the enumerated sibling");
        sibling.join().expect("snapshot sibling");
        assert!(
            found_current && found_sibling,
            "enumeration stopped before finding both live owned threads"
        );

        let invalid = core::ptr::null_mut();

        assert!(!SystemCalls.first_thread(invalid, &mut entry));
        assert!(!SystemCalls.next_thread(invalid, &mut entry));
    }

    #[test]
    fn system_open_thread_uses_the_requested_identifier() {
        // SAFETY: this takes no arguments and returns the calling thread's numeric identifier.
        let current = unsafe { GetCurrentThreadId() };
        let opened = SystemCalls.open_thread(current);

        assert!(!opened.is_null(), "the current thread can be opened for resumption");

        // SAFETY: the successful call above returned this newly owned handle.
        drop(unsafe { OwnedHandle::from_raw_handle(opened) });

        assert!(
            SystemCalls.open_thread(u32::MAX).is_null(),
            "an impossible thread identifier must not open some other thread"
        );
    }

    #[test]
    fn system_open_thread_does_not_grant_termination_access() {
        let mut command = sleeper();
        let mut child = TestChild::spawn(&mut command);
        let snapshot = SystemCalls.thread_snapshot();

        assert!(valid_snapshot(snapshot));

        // SAFETY: the successful snapshot call above returned this newly owned handle.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let thread = snapshot_thread(&snapshot, child.id()).expect("the suspended child's thread is listed");
        let opened = SystemCalls.open_thread(thread);

        assert!(valid_handle(opened), "the child thread can be opened for resumption");

        // SAFETY: `opened` is a live handle to a disposable external child's thread. The
        // production access mask deliberately lacks termination rights, so this call fails
        // without affecting the child; granting one extra access bit makes it observable.
        let terminated = unsafe { TerminateThread(opened, 37) };

        // SAFETY: the successful open call above returned this newly owned handle.
        drop(unsafe { OwnedHandle::from_raw_handle(opened) });

        if !win32_succeeded(terminated) {
            let _killed = child.kill();
        }
        let _status = child.wait().expect("the suspended child is reaped");

        assert!(
            !win32_succeeded(terminated),
            "the suspend/resume handle unexpectedly granted thread-termination access"
        );
    }

    #[test]
    fn invalid_handles_make_each_fallible_system_job_call_fail() {
        let invalid = core::ptr::null_mut();
        let mut association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: core::ptr::null_mut(),
            CompletionPort: core::ptr::null_mut(),
        };
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            // SAFETY: this Win32 information structure is plain old data.
            unsafe { mem::zeroed() };

        assert!(!SystemCalls.associate_completion_port(invalid, &mut association));
        assert!(!SystemCalls.configure_job(invalid, &mut limits));
        assert!(!SystemCalls.assign_process(invalid, invalid));
        assert!(!SystemCalls.query_accounting(INVALID_HANDLE_VALUE, &mut limits));
    }

    #[test]
    fn a_system_completion_read_reports_the_posted_message() {
        let completion = SystemCalls.create_completion_port();

        assert!(!completion.is_null(), "a completion port is created");

        // SAFETY: the successful call above returned this newly owned handle.
        let completion = unsafe { OwnedHandle::from_raw_handle(completion) };
        // SAFETY: the completion handle is live, and a null overlapped pointer is a valid packet
        // payload because this test reads only the message and key.
        let posted = unsafe {
            PostQueuedCompletionStatus(
                completion.as_raw_handle(),
                JOB_OBJECT_MSG_JOB_MEMORY_LIMIT,
                37,
                core::ptr::null_mut(),
            )
        };

        assert!(win32_succeeded(posted), "the completion packet is posted");

        let (mut message, mut key, mut overlapped) = (u32::default(), usize::default(), core::ptr::null_mut());

        assert!(SystemCalls.completion_status(completion.as_raw_handle(), &mut message, &mut key, &mut overlapped));
        assert_eq!(message, JOB_OBJECT_MSG_JOB_MEMORY_LIMIT);
        assert_eq!(key, 37);
        assert!(overlapped.is_null(), "the posted null payload was not preserved");
    }

    /// A child that outlives any test unless something kills it.
    ///
    /// `ping` against the loopback address is the one sleep every Windows install has; `timeout`
    /// refuses to run without a console, which is exactly the state a captured test harness leaves
    /// its children in.
    fn sleeper() -> Command {
        let mut command = Command::new("cmd");

        let _ = command
            .args(["/C", "ping", "-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        start_suspended(&mut command);

        command
    }

    /// Starts a child inside `job` and lets it run.
    ///
    /// The order is the one the design depends on and is worth repeating in the tests: the child is
    /// created suspended, assigned while it has still executed nothing, and only then released — so
    /// a test that observed the job's accounting is observing all of the child's life rather than
    /// all of it but the beginning.
    fn running_in(job: &Job, command: &mut Command) -> TestChild {
        let child = TestChild::spawn(command);

        assert!(job.assign(&child), "the job refused the child");
        assert!(release(child.id()), "the child never came out of suspension");

        child
    }

    /// Waits for the job transition under test to make the child exit.
    fn wait_for_end(child: &mut Child) -> ExitStatus {
        let _watchdog = Watchdog::new(child);
        child.wait().expect("the child exits after its job is terminated")
    }

    /// Reads back the policy installed on a job.
    fn flags(job: &Job) -> u32 {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            // SAFETY: the structure is plain old data and the call below overwrites it.
            unsafe { mem::zeroed() };

        // SAFETY: the handle is a live job, the information class matches the output structure,
        // and the output length is that structure's size.
        let queried = unsafe {
            QueryInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                core::ptr::from_mut(&mut limits).cast::<c_void>(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
                core::ptr::null_mut(),
            )
        };

        assert_ne!(queried, 0, "the job's limits could not be read back");

        limits.BasicLimitInformation.LimitFlags
    }

    /// A native fault is a test result, not an invitation to put up modal UI.
    ///
    /// Mutation routinely drives unsafe code into fail-fast paths. Without this policy Windows
    /// Error Reporting holds the faulting test open behind a dialog, so the run appears to have
    /// crashed and cannot collect the child's exit status until somebody clicks it.
    #[test]
    fn a_job_suppresses_unhandled_exception_dialogs() {
        let job = Job::create(None).expect("a job is created");

        assert_ne!(
            flags(&job) & JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
            0,
            "the job allows native faults to open Windows Error Reporting UI"
        );
    }

    /// Loader failures happen before a child can report anything through its own stderr.
    #[test]
    fn the_process_and_its_children_suppress_system_error_dialogs() {
        const CHILD: &str = "CARGO_GAMMA_ERROR_MODE_CHILD";

        if env::var_os(CHILD).is_none() {
            let output = Command::new(env::current_exe().expect("the test binary knows its own path"))
                .args([
                    "--exact",
                    "job::tests::the_process_and_its_children_suppress_system_error_dialogs",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .expect("the isolated error-mode test starts");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);

            assert!(output.status.success(), "the isolated error-mode test failed: {stderr}");
            assert!(
                stdout.contains("error mode verified"),
                "the isolated helper did not execute: {stdout}"
            );
            return;
        }

        // SAFETY: the isolated subprocess owns its process-wide error mode.
        let _previous = unsafe { SetErrorMode(0) };

        suppress_error_dialogs();

        // SAFETY: this reads the process's integer error-mode flags and touches no memory.
        let mode = unsafe { GetErrorMode() };
        let required = SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX;

        assert_eq!(mode & required, required, "the process still allows a child error dialog");
        println!("error mode verified");
    }

    #[test]
    fn start_suspended_keeps_an_immediate_child_from_running() {
        let job = Job::create(None).expect("a job is created");
        let mut command = Command::new("cmd");
        let _ = command.args(["/C", "exit", "/B", "0"]);

        start_suspended(&mut command);

        let mut child = TestChild::spawn(&mut command);

        assert!(job.assign(&child), "the suspended child can be assigned");
        thread::sleep(core::time::Duration::from_millis(100));
        assert!(
            child.try_wait().expect("the child status can be queried").is_none(),
            "the child ran before release"
        );
        assert!(release(child.id()), "the child is released");
        assert!(child.wait().expect("the released child exits").success());
    }

    #[test]
    fn the_system_resume_call_reports_the_previous_suspension_count() {
        let mut command = Command::new("cmd");
        let _ = command.args(["/C", "exit", "/B", "0"]);

        start_suspended(&mut command);

        let mut child = TestChild::spawn(&mut command);
        let snapshot = SystemCalls.thread_snapshot();

        assert!(valid_snapshot(snapshot));

        // SAFETY: the successful snapshot call above returned this newly owned handle.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let thread = snapshot_thread(&snapshot, child.id()).expect("the suspended child's thread is listed");
        let handle = SystemCalls.open_thread(thread);

        assert!(!handle.is_null(), "the suspended thread can be opened");

        // SAFETY: the successful open call above returned this newly owned handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };

        assert_eq!(SystemCalls.resume_thread(handle.as_raw_handle()), 1);
        assert!(child.wait().expect("the resumed child exits").success());
    }

    /// The job accounts for what ran in it, which is what the memory ceiling is read from.
    ///
    /// Asserted as growth from a known zero rather than as a bare non-zero peak, because a query
    /// that quietly failed also reports zero and `usage` turns failure into a default — so only the
    /// difference between the two readings distinguishes accounting that works from accounting that
    /// is not happening at all.
    #[test]
    fn a_job_reports_a_peak_that_grew_once_something_ran_in_it() {
        let job = Job::create(None).expect("a job is created");

        assert_eq!(job.usage().0, Some(0), "an empty job had already accounted for something");

        let mut command = Command::new("cmd");

        let _ = command
            .args(["/C", "ping", "-n", "2", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        start_suspended(&mut command);

        let mut child = running_in(&job, &mut command);
        let _status = child.wait().expect("the child finishes");

        let usage = job.usage();

        assert!(usage.0.is_some_and(|peak| peak > 0), "the job accounted for nothing: {usage:?}");
        assert!(!usage.1, "a job with no limit reported exhaustion: {usage:?}");
    }

    #[test]
    fn an_unlimited_job_has_no_completion_port_or_memory_limit_flag() {
        let job = Job::create(None).expect("a job is created");

        assert!(job.completion.is_none());
        assert!(job.limit.is_none());
        assert_eq!(flags(&job) & JOB_OBJECT_LIMIT_JOB_MEMORY, 0);
    }

    #[test]
    fn a_limited_job_installs_its_completion_port_and_memory_limit() {
        let job = Job::create(Some(FAULT_TEST_LIMIT)).expect("a limited job is created");
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
            // SAFETY: the structure is plain old data and the call below overwrites it.
            unsafe { mem::zeroed() };
        let queried = SystemCalls.query_accounting(job.handle, &mut limits);

        assert!(queried, "the limited job can be queried");
        assert!(job.completion.is_some());
        assert_eq!(job.limit, Some(FAULT_TEST_LIMIT));
        assert_ne!(flags(&job) & JOB_OBJECT_LIMIT_JOB_MEMORY, 0);
        assert_eq!(
            u64::try_from(limits.JobMemoryLimit).expect("usize always fits in u64 on Windows"),
            FAULT_TEST_LIMIT
        );
    }

    /// A high-water mark is measurement, not evidence that the next commit was refused.
    #[test]
    fn a_peak_equal_to_the_limit_without_a_violation_is_not_exhaustion() {
        let usage = usage_from(Some(4096), Some(4096), false);

        assert_eq!(usage.0, Some(4096));
        assert!(!usage.1, "{usage:?}");
    }

    /// The completion-port event, rather than the peak, is sufficient evidence of exhaustion.
    #[test]
    fn a_job_memory_limit_event_marks_the_workload_exhausted() {
        let usage = usage_from(Some(4096), Some(4095), true);

        assert!(usage.1, "{usage:?}");
    }

    #[test]
    fn a_completion_message_is_consumed_once_and_then_remembered() {
        let job = Job::create(Some(FAULT_TEST_LIMIT)).expect("a limited job is created");
        let _message = native_faults::arm(NativeCall::MemoryLimitMessage);

        let first = job.usage();
        let second = job.usage();

        assert!(first.1, "the injected kernel message marks the first reading exhausted");
        assert!(second.1, "the consumed kernel message remains remembered");
    }

    #[test]
    fn a_job_without_a_completion_port_cannot_report_a_memory_limit_hit() {
        let job = Job::create(None).expect("an unlimited job is created");

        assert!(!job.memory_limit_was_hit());
    }

    #[test]
    fn parallel_shared_state_job_usage_queries_agree() {
        let job = Arc::new(Job::create(Some(1024 * 1024 * 1024)).expect("a job is created"));

        thread::scope(|scope| {
            for _reader in 0..8 {
                let job = Arc::clone(&job);

                let _reader = scope.spawn(move || {
                    for _query in 0..100 {
                        let usage = job.usage();

                        assert_eq!(usage, (Some(0), false), "every reader of the empty job must agree");
                    }
                });
            }
        });
    }

    /// An ordinary test failure must not be relabelled as memory exhaustion merely because it ran
    /// in a memory-limited job.
    #[test]
    fn an_unrelated_failing_child_is_not_memory_exhaustion() {
        let job = Job::create(Some(1024 * 1024 * 1024)).expect("a job is created");
        let mut command = Command::new("cmd");

        let _ = command.args(["/C", "exit /B 1"]).stdout(Stdio::null()).stderr(Stdio::null());

        start_suspended(&mut command);

        let mut child = running_in(&job, &mut command);
        let status = child.wait().expect("the child finishes");
        let usage = job.usage();

        assert_eq!(status.code(), Some(1), "the child must fail for its requested ordinary reason");
        assert!(!usage.1, "an ordinary failure was called exhaustion: {usage:?}");
    }

    /// A process that actually tries to pass the hard ceiling produces the event `usage` trusts.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    #[ignore = "requires a Windows job-memory limit violation; run explicitly"]
    fn a_job_memory_limit_violation_is_reported() {
        const LIMIT: u64 = 256 * 1024 * 1024;

        let job = Job::create(Some(LIMIT)).expect("a limited job is created");
        let executable = env::current_exe().expect("the test binary knows its own path");
        let mut command = Command::new(executable);

        let _ = command
            .args([
                "--exact",
                "job::tests::the_child_attempts_to_pass_its_job_memory_limit",
                "--nocapture",
            ])
            .env("CARGO_GAMMA_JOB_LIMIT_REGRESSION_CHILD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        start_suspended(&mut command);

        let mut child = running_in(&job, &mut command);
        let status = child.wait().expect("the child finishes");
        let usage = job.usage();

        assert!(status.success(), "the allocation child did not complete: {status}");
        assert!(usage.1, "the kernel reported no job-memory violation: {usage:?}");
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn the_child_attempts_to_pass_its_job_memory_limit() {
        if env::var_os("CARGO_GAMMA_JOB_LIMIT_REGRESSION_CHILD").is_none() {
            return;
        }

        let mut blocks: Vec<Vec<u8>> = Vec::new();

        for _ in 0..64 {
            let mut block = Vec::new();

            if block.try_reserve_exact(JOB_LIMIT_REGRESSION_BLOCK).is_err() {
                return;
            }

            block.resize(JOB_LIMIT_REGRESSION_BLOCK, 0);
            blocks.push(block);
        }

        assert_eq!(core::hint::black_box(blocks.len()), 64);
        panic!("the job allowed more than one GiB to be committed");
    }

    /// Terminating a job kills what is in it, which is how a timed-out or cancelled mutant ends.
    ///
    /// Distinct from the drop above: a run that has decided a mutant is finished still holds the
    /// job, because it is about to read the accounting off it.
    #[test]
    fn terminating_a_job_kills_the_child_in_it() {
        let job = Job::create(None).expect("a job is created");
        let mut command = sleeper();
        let mut child = running_in(&job, &mut command);

        assert!(
            child.try_wait().expect("the child's status can be read").is_none(),
            "the child was not running to begin with, so its death proves nothing"
        );

        job.terminate().expect("the live test job can be terminated");

        let status = child.wait().expect("the terminated child exits");

        assert_eq!(status.code(), Some(1), "the job termination code is preserved");
    }

    /// The number of kernel handles this process currently holds.
    ///
    /// A handle leaked in an error arm is invisible in that arm's own result — the call reports
    /// failure either way — so it is measured instead, across enough repetitions that one leak per
    /// repetition cannot be mistaken for ordinary drift.
    fn handle_count() -> u32 {
        let mut count = 0_u32;

        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that needs no closing.
        let process = unsafe { GetCurrentProcess() };
        // SAFETY: the pseudo-handle remains valid for the duration of the call, and the output
        // argument addresses a live, initialized `u32` this call writes through.
        let queried = unsafe { GetProcessHandleCount(process, &raw mut count) };

        assert_ne!(queried, 0, "the process handle count could not be read");

        count
    }

    /// Runs a process-global handle-count assertion without concurrent tests changing the count.
    fn delegate_handle_count_test(test: &str) -> bool {
        const CHILD: &str = "CARGO_GAMMA_HANDLE_COUNT_CHILD";

        if env::var_os(CHILD).is_some() {
            return false;
        }

        let output = Command::new(env::current_exe().expect("the test binary knows its own path"))
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .expect("the isolated handle-count test starts");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            output.status.success(),
            "the isolated handle-count test failed: {}\n{stdout}\n{stderr}",
            output.status
        );
        assert!(stdout.contains(test), "the exact filter did not run `{test}`\n{stdout}\n{stderr}");

        true
    }

    /// A job that cannot be created is refused, rather than reported as containment.
    ///
    /// The one answer that must never be given here is a `Job` that holds nothing: the caller uses
    /// its existence as the proof that a subtree can be terminated, and `prepare` refuses a launch
    /// on the strength of this `None`.
    #[test]
    fn a_job_that_cannot_be_created_is_refused() {
        let _armed = native_faults::arm(NativeCall::CreateJob);

        assert!(Job::create(None).is_none(), "a job that was never created was handed out");
    }

    /// Every later step of creation is equally fatal to the job, and none of them degrades it.
    ///
    /// A limited job whose completion port is missing or unassociated cannot report a violation,
    /// and a job whose limits never went in has neither ceiling nor kill-on-close. Each of those
    /// would be a boundary the caller believes in and does not have.
    #[test]
    fn a_job_that_cannot_be_completely_configured_is_refused() {
        for (call, limit) in [
            (NativeCall::CompletionPort, Some(FAULT_TEST_LIMIT)),
            (NativeCall::AssociatePort, Some(FAULT_TEST_LIMIT)),
            (NativeCall::ConfigureJob, Some(FAULT_TEST_LIMIT)),
            (NativeCall::ConfigureJob, None),
        ] {
            let _armed = native_faults::arm(call);

            assert!(
                Job::create(limit).is_none(),
                "a job whose {call:?} failed was handed out as a containment boundary"
            );
        }
    }

    /// A refused creation closes everything it had already opened.
    ///
    /// The arms above run only on a machine that has run out of something, which is exactly when a
    /// leaked handle compounds. Measured rather than reasoned about, because the ownership here is
    /// split between a raw `HANDLE` closed by `Drop` and an `OwnedHandle` closed by scope.
    #[test]
    fn a_refused_job_creation_closes_what_it_opened() {
        if delegate_handle_count_test("job::tests::a_refused_job_creation_closes_what_it_opened") {
            return;
        }

        for _warmup in 0..HANDLE_LEAK_WARMUPS {
            let _armed = native_faults::arm(NativeCall::ConfigureJob);
            let _refused = Job::create(Some(FAULT_TEST_LIMIT));
        }

        let before = handle_count();

        for _repeat in 0..HANDLE_LEAK_REPEATS {
            for call in [NativeCall::CompletionPort, NativeCall::AssociatePort, NativeCall::ConfigureJob] {
                let _armed = native_faults::arm(call);

                assert!(Job::create(Some(FAULT_TEST_LIMIT)).is_none());
            }
        }

        let after = handle_count();

        assert!(
            after <= before + ALLOWED_HANDLE_DRIFT,
            "{HANDLE_LEAK_REPEATS} refused job creations grew the handle count from {before} to {after}"
        );
    }

    /// A job that will not take its child says so, so the caller can end the child instead.
    #[test]
    fn a_job_that_refuses_its_child_reports_it_rather_than_claiming_containment() {
        let job = Job::create(None).expect("a job is created");
        let mut command = sleeper();
        let mut child = TestChild::spawn(&mut command);

        let _armed = native_faults::arm(NativeCall::AssignProcess);

        assert!(!job.assign(&child), "a refused assignment was reported as containment");

        // What the caller does with that answer, and what this test must not leave behind: the
        // child is still suspended and is in no job, so nothing but this ends it.
        let _killed = child.kill();
        let _reaped = child.wait().expect("the unassigned child is reaped");
    }

    /// Every way the resume can fail is reported, and leaves the child suspended rather than lost.
    ///
    /// A `true` here from a child that never came out of suspension is the worst answer available:
    /// the run would wait out the whole timeout on a process that has executed nothing, once per
    /// mutant. The child must also still be killable afterwards, which is what the caller does.
    #[test]
    fn a_resume_that_fails_is_reported_and_leaves_the_child_killable() {
        if !native_smoke_enabled() {
            return;
        }
        for call in [
            NativeCall::Snapshot,
            NativeCall::ThreadEnumeration,
            NativeCall::OpenThread,
            NativeCall::ResumeThread,
        ] {
            let job = Job::create(None).expect("a job is created");
            let mut command = sleeper();
            let mut child = TestChild::spawn(&mut command);

            assert!(job.assign(&child), "the job refused the child");

            let _armed = native_faults::arm(call);

            assert!(!release(child.id()), "a failed {call:?} was reported as a successful resume");
            assert!(
                child.try_wait().expect("the child's status can be read").is_none(),
                "a failed {call:?} did not leave the child suspended, so nothing was tested"
            );

            job.terminate().expect("the suspended test child remains reachable through its job");
            assert_eq!(
                wait_for_end(&mut child).code(),
                Some(1),
                "explicit job termination preserves its requested exit code"
            );
        }
    }

    /// A failed resume closes the snapshot and thread handles it opened on the way to failing.
    #[test]
    fn a_failed_resume_closes_what_it_opened() {
        for fault in [NativeCall::ThreadEnumeration, NativeCall::OpenThread, NativeCall::ResumeThread] {
            let (snapshot_peer, snapshot) = non_inheritable_pipe();
            let (thread_peer, thread) = if matches!(fault, NativeCall::ResumeThread) {
                let (peer, writer) = non_inheritable_pipe();
                (Some(peer), Some(writer))
            } else {
                (None, None)
            };

            release_script::run(snapshot, thread, fault, || {
                use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;

                let broken = Some(i32::try_from(ERROR_BROKEN_PIPE).expect("the Win32 broken-pipe code fits in i32"));
                assert_eq!(
                    peek_pipe(&snapshot_peer)
                        .expect_err("release must close the snapshot owner")
                        .raw_os_error(),
                    broken,
                    "{fault:?}: snapshot writer"
                );
                if let Some(peer) = &thread_peer {
                    assert_eq!(
                        peek_pipe(peer).expect_err("release must close the thread owner").raw_os_error(),
                        broken,
                        "{fault:?}: thread writer"
                    );
                }
            });
        }
    }

    fn non_inheritable_pipe() -> (OwnedHandle, OwnedHandle) {
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
        use windows_sys::Win32::System::Pipes::CreatePipe;

        let mut read = core::ptr::null_mut();
        let mut write = core::ptr::null_mut();
        // SAFETY: both outputs refer to initialized handle slots. Null security attributes
        // create both handles non-inheritable, even with concurrent child-process spawns.
        let created = unsafe { CreatePipe(&raw mut read, &raw mut write, core::ptr::null(), 0) };
        assert_ne!(created, 0, "CreatePipe failed: {}", io::Error::last_os_error());
        // SAFETY: successful CreatePipe transfers ownership of the valid read handle.
        let reader = unsafe { OwnedHandle::from_raw_handle(read) };
        // SAFETY: successful CreatePipe also transfers the distinct valid write handle.
        let writer = unsafe { OwnedHandle::from_raw_handle(write) };
        for end in [&reader, &writer] {
            let mut flags = 0;
            // SAFETY: the owner keeps the pipe end live and flags points to initialized storage.
            let inspected = unsafe { GetHandleInformation(end.as_raw_handle(), &raw mut flags) };
            assert_ne!(inspected, 0, "GetHandleInformation failed: {}", io::Error::last_os_error());
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0, "a surrogate pipe end must not be inheritable");
        }
        assert_eq!(
            peek_pipe(&reader).expect("the sole writer is still live"),
            0,
            "a surrogate must be empty"
        );

        (reader, writer)
    }

    fn peek_pipe(reader: &OwnedHandle) -> io::Result<u32> {
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;

        let mut available = 0;
        // SAFETY: reader is the live, privately held read end. The only output is the initialized
        // byte count; requesting no bytes and using a pipe with no other readers avoids a read wait.
        let peeked = unsafe {
            PeekNamedPipe(
                reader.as_raw_handle(),
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                &raw mut available,
                core::ptr::null_mut(),
            )
        };
        if peeked == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(available)
        }
    }

    /// Accounting failures are supplied by the backend used by the production usage algorithm.
    #[test]
    fn accounting_call_failures_do_not_invent_peak_or_limit_evidence() {
        let job = Job::create(Some(FAULT_TEST_LIMIT)).expect("a limited job is created");

        let query_failure = native_faults::arm(NativeCall::QueryAccounting);
        let (peak, exhausted) = job.usage();

        assert!(peak.is_none(), "a failed accounting query invented a peak");
        assert!(!exhausted, "a failed accounting query invented a limit violation");

        drop(query_failure);

        let _status_failure = native_faults::arm(NativeCall::CompletionStatus);
        let (_peak, exhausted) = job.usage();

        assert!(!exhausted, "a failed completion-port read invented a limit violation");
    }

    #[test]
    fn in_job_answers_preserve_failure_outside_and_inside() {
        assert_eq!(in_job_answer(&JobMembershipQuery { queried: 0, inside: 0 }), None);
        assert_eq!(in_job_answer(&JobMembershipQuery { queried: 1, inside: 0 }), Some(false));
        assert_eq!(in_job_answer(&JobMembershipQuery { queried: 1, inside: 1 }), Some(true));
    }

    #[test]
    fn in_any_job_distinguishes_an_unassigned_child_from_an_assigned_one() {
        if !native_smoke_enabled() {
            return;
        }
        let job = Job::create(None).expect("a job is created");
        let mut command = sleeper();
        let mut child = TestChild::spawn(&mut command);

        assert!(
            in_any_job(&child).is_some(),
            "the child's pre-assignment containment can be queried"
        );
        assert!(job.assign(&child), "the job accepts the child");
        assert_eq!(in_any_job(&child), Some(true));

        job.terminate().expect("the assigned child can be terminated");
        assert_eq!(
            wait_for_end(&mut child).code(),
            Some(1),
            "explicit job termination preserves its requested exit code"
        );
    }

    /// A termination that did not happen is not mistaken for one that did.
    ///
    /// The error and the still-live child both show that the injected call did not terminate the
    /// job; a later successful call proves the subtree remains reachable for cleanup.
    #[test]
    fn a_termination_that_fails_leaves_the_subtree_reachable() {
        if !native_smoke_enabled() {
            return;
        }
        let job = Job::create(None).expect("a job is created");
        let mut command = sleeper();
        let mut child = running_in(&job, &mut command);

        let _armed = native_faults::arm(NativeCall::TerminateJob);

        job.terminate().expect_err("the injected termination failure is reported");

        assert!(
            child.try_wait().expect("the child's status can be read").is_none(),
            "the injected failure did not prevent the termination, so nothing was tested"
        );

        job.terminate()
            .expect("the live test job remains terminable after the injected failure");

        assert_eq!(
            wait_for_end(&mut child).code(),
            Some(1),
            "explicit job termination preserves its requested exit code"
        );
    }
}
