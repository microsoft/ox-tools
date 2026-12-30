// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Identity-bound Linux process observation and signalling.
//!
//! A retained procfs directory identifies the original process even after its numeric PID is
//! reused. Metadata is read through that directory and signals use `pidfd_send_signal`, which
//! accepts procfs process directories on Linux 5.1 and later. No numeric-PID signal fallback is
//! used. Callers establish ownership and decide when to stop, resume or kill a process.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};

/// One process-directed cleanup operation; none addresses the process's group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signal {
    /// Request suspension of every thread.
    Stop,
    /// Request resumption of suspended threads.
    Resume,
    /// Request termination of every thread.
    Kill,
}

/// A retained identity and the parent/group observed when it was opened.
#[derive(Debug)]
pub struct Process {
    directory: Directory,
    id: i32,
    parent: i32,
    group: i32,
}

impl Process {
    /// Opens a process identity and reads its parent and process group.
    ///
    /// # Errors
    ///
    /// Returns an invalid-input error for a nonpositive PID, the procfs open/read/parse error,
    /// or `Interrupted` before another open/read when cancellation is observed.
    pub fn open(id: i32, cancelled: &impl Fn() -> bool) -> io::Result<Self> {
        Self::open_with(id, |id| File::open(format!("/proc/{id}")).map(Directory::Native), cancelled)
    }

    fn open_with(id: i32, open: impl FnOnce(i32) -> io::Result<Directory>, cancelled: &impl Fn() -> bool) -> io::Result<Self> {
        if id <= 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a process PID must be positive"));
        }
        check_cancelled(cancelled)?;
        let directory = open(id)?;
        let mut process = Self {
            directory,
            id,
            parent: 0,
            group: 0,
        };
        check_cancelled(cancelled)?;
        let stat = parse_stat(&process.directory.read(Path::new("stat"))?)?;
        process.parent = stat.parent;
        process.group = stat.group;
        Ok(process)
    }

    /// The PID observed when this identity was opened, not a signalling handle.
    #[must_use]
    pub const fn id(&self) -> i32 {
        self.id
    }

    /// The parent PID observed when this identity was opened.
    #[must_use]
    pub const fn parent(&self) -> i32 {
        self.parent
    }

    /// Reads this identity's current process group, or `None` if it is gone.
    ///
    /// Read after suspension when deciding whether a process escaped its original group:
    /// membership can change between the initial discovery and delivery of `SIGSTOP`.
    ///
    /// # Errors
    ///
    /// Returns procfs read/parse errors other than a disappeared retained process.
    pub fn group(&self) -> io::Result<Option<i32>> {
        Ok(read_stat(self.directory.read(Path::new("stat")))?.map(|stat| stat.group))
    }

    /// Lists current members of a process group, retaining each matching identity.
    ///
    /// Returns retained identities alongside the scan result, including partial discoveries.
    ///
    /// # Errors
    ///
    /// Returns procfs enumeration, open, read or parse errors, except for disappearing processes.
    /// Cancellation returns `Interrupted` with retained partial identities before another entry
    /// is read or opened. Procfs and the caller must use the same PID namespace.
    pub fn members(group: i32, cancelled: &impl Fn() -> bool) -> (Vec<Self>, io::Result<()>) {
        scan(
            || Entries::read(Path::new("/proc")),
            |id| Self::open(id, cancelled),
            |process| process.group == group,
            cancelled,
        )
    }

    /// Lists children while the caller keeps this process stopped.
    ///
    /// Confirm suspension with [`Self::threads_stopped`] before scanning; sending [`Signal::Stop`]
    /// is only a request, and the identity checks here do not establish suspension.
    /// An already-absent parent yields no candidates and an empty successful result. If it
    /// disappears during the scan, candidate parentage can no longer establish ownership.
    ///
    /// Partial discoveries are returned only after the retained parent's identity is revalidated.
    ///
    /// # Errors
    ///
    /// Returns discovery errors as for [`Self::members`]. A parent that disappears during the
    /// scan is an error: numeric parentage would no longer establish ownership. Parent
    /// revalidation still occurs for a cancelled scan before partial identities are returned.
    pub fn children(&self, cancelled: &impl Fn() -> bool) -> (Vec<Self>, io::Result<()>) {
        if let Err(cause) = check_cancelled(cancelled) {
            return (Vec::new(), Err(cause));
        }
        self.children_with(|| {
            scan(
                || Entries::read(Path::new("/proc")),
                |id| Self::open(id, cancelled),
                |process| process.parent == self.id,
                cancelled,
            )
        })
    }

    fn children_with(&self, scan_children: impl FnOnce() -> (Vec<Self>, io::Result<()>)) -> (Vec<Self>, io::Result<()>) {
        match read_stat(self.directory.read(Path::new("stat"))) {
            Ok(Some(_)) => {}
            Ok(None) => return (Vec::new(), Ok(())),
            Err(cause) => return (Vec::new(), Err(cause)),
        }
        let (children, scanned) = scan_children();
        match read_stat(self.directory.read(Path::new("stat"))) {
            Ok(Some(_)) => (children, scanned),
            Ok(None) => (
                Vec::new(),
                Err(io::Error::other("the retained parent disappeared during child discovery")),
            ),
            Err(cause) => (Vec::new(), Err(cause)),
        }
    }

    /// Requests one identity-bound cleanup transition for this process's threads.
    ///
    /// Success means the kernel accepted the signal or the retained identity was already absent.
    /// It does not confirm the requested state; use [`Self::threads_stopped`] or
    /// [`Self::threads_exited`] when observation is required.
    ///
    /// # Errors
    ///
    /// Returns the kernel signalling error, including unavailable or blocked Linux 5.1+
    /// `pidfd_send_signal`. An already-dead retained identity (`ESRCH`) is successfully absent.
    pub fn send(&self, signal: Signal) -> io::Result<()> {
        let number = match signal {
            Signal::Stop => libc::SIGSTOP,
            Signal::Resume => libc::SIGCONT,
            Signal::Kill => libc::SIGKILL,
        };
        match self.directory.signal(number) {
            Err(cause) if cause.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            result => result,
        }
    }

    /// Whether every thread is job-control stopped (`T`) or terminal (`Z`, `X`, `x`).
    ///
    /// # Errors
    ///
    /// Returns procfs enumeration/read/parse errors other than disappeared threads, or
    /// `Interrupted` at a cancellation checkpoint before further enumeration or observation.
    pub fn threads_stopped(&self, cancelled: &impl Fn() -> bool) -> io::Result<bool> {
        self.quiescent(false, cancelled)
    }

    /// Whether every thread is terminal (`Z`, `X`, `x`), even if a zombie leader retains the PID.
    ///
    /// A stopped but live thread does not satisfy this observation.
    ///
    /// # Errors
    ///
    /// As for [`Self::threads_stopped`].
    pub fn threads_exited(&self, cancelled: &impl Fn() -> bool) -> io::Result<bool> {
        self.quiescent(true, cancelled)
    }

    fn quiescent(&self, dead: bool, cancelled: &impl Fn() -> bool) -> io::Result<bool> {
        check_cancelled(cancelled)?;
        let tasks = match self.directory.tasks() {
            Ok(tasks) => tasks,
            Err(cause) if absent(&cause) => return Ok(true),
            Err(cause) => return Err(cause),
        };
        let mut tasks = tasks;
        loop {
            check_cancelled(cancelled)?;
            let Some(task) = tasks.next() else {
                break;
            };
            let task = task?;
            check_cancelled(cancelled)?;
            let Some(stat) = read_stat(self.directory.read(&Path::new("task").join(task).join("stat")))? else {
                continue;
            };
            if !matches!(stat.state, b'Z' | b'X' | b'x') && (dead || stat.state != b'T') {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Debug)]
enum Directory {
    Native(File),
    #[cfg(test)]
    Scripted(tests::Script),
}

impl Directory {
    fn read(&self, relative: &Path) -> io::Result<Vec<u8>> {
        match self {
            Self::Native(file) => fs::read(path(file).join(relative)),
            #[cfg(test)]
            Self::Scripted(script) => script.read(relative),
        }
    }

    fn tasks(&self) -> io::Result<Entries> {
        match self {
            Self::Native(file) => Entries::read(&path(file).join("task")),
            #[cfg(test)]
            Self::Scripted(script) => script.tasks(),
        }
    }

    fn signal(&self, number: libc::c_int) -> io::Result<()> {
        let file = match self {
            Self::Native(file) => file,
            #[cfg(test)]
            Self::Scripted(script) => return script.signal(number),
        };
        // SAFETY: the owned descriptor stays open throughout the call. Null siginfo and zero
        // flags request process-directed signalling without reading any caller-provided memory.
        // The kernel binds the signal to this procfs object, never to a replacement numeric PID.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                file.as_raw_fd(),
                number,
                core::ptr::null::<libc::siginfo_t>(),
                0_u32,
            )
        };
        signal_result(result, io::Error::last_os_error)
    }
}

fn signal_result(result: libc::c_long, last_error: impl FnOnce() -> io::Error) -> io::Result<()> {
    if result == 0 { Ok(()) } else { Err(last_error()) }
}

fn path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

enum Entries {
    Native(fs::ReadDir),
    #[cfg(test)]
    Scripted(std::vec::IntoIter<io::Result<OsString>>),
}

impl Entries {
    fn read(path: &Path) -> io::Result<Self> {
        fs::read_dir(path).map(Self::Native)
    }
}

impl Iterator for Entries {
    type Item = io::Result<OsString>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Native(entries) => entries.next().map(|entry| entry.map(|entry| entry.file_name())),
            #[cfg(test)]
            Self::Scripted(entries) => entries.next(),
        }
    }
}

fn scan(
    entries: impl FnOnce() -> io::Result<Entries>,
    mut open: impl FnMut(i32) -> io::Result<Process>,
    mut selected: impl FnMut(&Process) -> bool,
    cancelled: &impl Fn() -> bool,
) -> (Vec<Process>, io::Result<()>) {
    let mut found = Vec::new();
    if let Err(cause) = check_cancelled(cancelled) {
        return (found, Err(cause));
    }
    let mut entries = match entries() {
        Ok(entries) => entries,
        Err(cause) => return (found, Err(cause)),
    };
    loop {
        if let Err(cause) = check_cancelled(cancelled) {
            return (found, Err(cause));
        }
        let Some(entry) = entries.next() else {
            break;
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(cause) => return (found, Err(cause)),
        };
        let Some(id) = entry.to_str().and_then(|name| name.parse::<i32>().ok()) else {
            continue;
        };
        if let Err(cause) = check_cancelled(cancelled) {
            return (found, Err(cause));
        }
        match open(id) {
            Ok(process) if selected(&process) => found.push(process),
            Ok(_) => {}
            Err(cause) if absent(&cause) => {}
            Err(cause) => return (found, Err(cause)),
        }
    }
    (found, Ok(()))
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::from(io::ErrorKind::Interrupted))
    } else {
        Ok(())
    }
}

fn absent(cause: &io::Error) -> bool {
    matches!(cause.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

struct Stat {
    state: u8,
    parent: i32,
    group: i32,
}

fn read_stat(bytes: io::Result<Vec<u8>>) -> io::Result<Option<Stat>> {
    match bytes {
        Ok(bytes) => parse_stat(&bytes).map(Some),
        Err(cause) if absent(&cause) => Ok(None),
        Err(cause) => Err(cause),
    }
}

fn parse_stat(bytes: &[u8]) -> io::Result<Stat> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed procfs process stat");
    // comm can contain whitespace, closing parentheses and non-UTF-8 bytes.
    let end = bytes.iter().rposition(|byte| *byte == b')').ok_or_else(invalid)?;
    let mut fields = bytes[end + 1..].split(u8::is_ascii_whitespace).filter(|field| !field.is_empty());
    let state = match fields.next() {
        Some([state]) => *state,
        _ => return Err(invalid()),
    };
    let mut integer = || {
        core::str::from_utf8(fields.next().ok_or_else(invalid)?)
            .map_err(|_encoding| invalid())?
            .parse::<i32>()
            .map_err(|_number| invalid())
    };
    Ok(Stat {
        state,
        parent: integer()?,
        group: integer()?,
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    use super::*;

    #[derive(Debug)]
    enum Call {
        Read(&'static str, io::Result<Vec<u8>>),
        Tasks(io::Result<Vec<io::Result<OsString>>>),
        Signal(i32, io::Result<()>),
    }

    #[derive(Clone, Debug)]
    pub(super) struct Script(Rc<RefCell<VecDeque<Call>>>);

    impl Script {
        fn new(calls: impl IntoIterator<Item = Call>) -> Self {
            Self(Rc::new(RefCell::new(calls.into_iter().collect())))
        }

        fn next(&self) -> Call {
            self.0.borrow_mut().pop_front().expect("every effect must be explicitly scripted")
        }

        pub(super) fn read(&self, relative: &Path) -> io::Result<Vec<u8>> {
            let Call::Read(expected, result) = self.next() else {
                panic!("expected a scripted read");
            };
            assert_eq!(relative, Path::new(expected));
            result
        }

        pub(super) fn tasks(&self) -> io::Result<Entries> {
            let Call::Tasks(result) = self.next() else {
                panic!("expected scripted task enumeration");
            };
            result.map(|entries| Entries::Scripted(entries.into_iter()))
        }

        pub(super) fn signal(&self, number: i32) -> io::Result<()> {
            let Call::Signal(expected, result) = self.next() else {
                panic!("expected a scripted signal");
            };
            assert_eq!(number, expected);
            result
        }

        fn done(&self) {
            assert!(self.0.borrow().is_empty(), "every scripted effect must be consumed");
        }

        fn process(&self, id: i32) -> Process {
            Process::open_with(
                id,
                |actual| {
                    assert_eq!(actual, id);
                    Ok(Directory::Scripted(self.clone()))
                },
                &|| false,
            )
            .unwrap()
        }
    }

    fn stat(id: i32, state: char, parent: i32, group: i32) -> Vec<u8> {
        format!("{id} (fixture) {state} {parent} {group}").into_bytes()
    }

    fn error<T>(number: i32) -> io::Result<T> {
        Err(io::Error::from_raw_os_error(number))
    }

    fn entries(names: &[&str]) -> Entries {
        Entries::Scripted(names.iter().map(|name| Ok(OsString::from(name))).collect::<Vec<_>>().into_iter())
    }

    #[test]
    fn linux_process_handle_parses_parentage_after_arbitrary_comm() {
        let stat = parse_stat(b"42 (a ) b\xff) T 12 34 56 0 0").unwrap();
        assert_eq!((stat.state, stat.parent, stat.group), (b'T', 12, 34));
        for malformed in [
            b"42 no comm".as_slice(),
            b"42 (x) RR 12 34",
            b"42 (x) R 12",
            b"42 (x) R nope 34",
            b"42 (x) R \xff 34",
        ] {
            assert_eq!(parse_stat(malformed).err().unwrap().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn linux_process_handle_discovery_rejects_lost_parentage_and_bad_entries() {
        for id in [0, -1] {
            let cause = Process::open_with(id, |_| panic!("invalid PID must never open"), &|| false).unwrap_err();
            assert_eq!(cause.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(cause.to_string(), "a process PID must be positive");
        }
        let parent_script = Script::new([
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
        ]);
        let parent = parent_script.process(42);
        let child_script = Script::new([Call::Read("stat", Ok(stat(43, 'T', 42, 43)))]);
        let (children, scanned) = parent.children_with(|| {
            scan(
                || Ok(entries(&["not-a-pid", "43", "44"])),
                |id| match id {
                    43 => Ok(child_script.process(43)),
                    44 => error(libc::ENOENT),
                    _ => panic!("unexpected process open"),
                },
                |process| process.parent() == parent.id(),
                &|| false,
            )
        });
        scanned.unwrap();
        assert_eq!(children.iter().map(Process::id).collect::<Vec<_>>(), [43]);
        parent_script.done();
        child_script.done();

        let lost = Script::new([
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("stat", error(libc::ESRCH)),
            Call::Read("stat", error(libc::ENOENT)),
            Call::Read("stat", error(libc::ESRCH)),
        ]);
        let parent = lost.process(42);
        let (children, scanned) = parent.children_with(|| (Vec::new(), Ok(())));
        assert!(children.is_empty());
        let cause = scanned.unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::Other);
        assert_eq!(cause.to_string(), "the retained parent disappeared during child discovery");
        let (children, scanned) = parent.children(&|| false);
        scanned.unwrap();
        assert!(children.is_empty());
        assert!(parent.group().unwrap().is_none());
        lost.done();
    }

    #[test]
    fn linux_process_handle_observation_preserves_procfs_and_signal_errors() {
        let script = Script::new([
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Tasks(error(libc::ENOTDIR)),
            Call::Tasks(Ok(vec![Ok("42".into())])),
            Call::Read("task/42/stat", error(libc::ENOENT)),
            Call::Tasks(Ok(vec![Ok("42".into())])),
            Call::Read("task/42/stat", error(libc::EISDIR)),
            Call::Tasks(error(libc::ESRCH)),
            Call::Signal(libc::SIGCONT, error(libc::EPERM)),
        ]);
        let process = script.process(42);
        assert_eq!(process.threads_exited(&|| false).unwrap_err().raw_os_error(), Some(libc::ENOTDIR));
        assert!(process.threads_exited(&|| false).unwrap(), "a vanished task is terminal");
        assert_eq!(process.threads_stopped(&|| false).unwrap_err().raw_os_error(), Some(libc::EISDIR));
        assert!(process.threads_exited(&|| false).unwrap());
        assert_eq!(process.send(Signal::Resume).unwrap_err().raw_os_error(), Some(libc::EPERM));
        script.done();
        signal_result(0, || panic!("successful syscall must not read errno")).unwrap();
        assert_eq!(
            signal_result(-1, || io::Error::from_raw_os_error(libc::EINVAL))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
    }

    #[test]
    fn linux_process_handle_tracks_threads_and_keeps_stale_signals_identity_bound() {
        let script = Script::new([
            Call::Read("stat", Ok(stat(42, 'R', 1, 42))),
            Call::Signal(libc::SIGSTOP, Ok(())),
            Call::Tasks(Ok(vec![Ok("42".into()), Ok("43".into())])),
            Call::Read("task/42/stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("task/43/stat", Ok(stat(43, 'R', 1, 42))),
            Call::Tasks(Ok(vec![Ok("42".into()), Ok("43".into())])),
            Call::Read("task/42/stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("task/43/stat", Ok(stat(43, 'T', 1, 42))),
            Call::Signal(libc::SIGCONT, Ok(())),
            Call::Tasks(Ok(vec![Ok("42".into())])),
            Call::Read("task/42/stat", Ok(stat(42, 'R', 1, 42))),
            Call::Signal(libc::SIGKILL, Ok(())),
            Call::Tasks(Ok(vec![Ok("42".into())])),
            Call::Read("task/42/stat", Ok(stat(42, 'Z', 1, 42))),
            Call::Signal(libc::SIGSTOP, error(libc::ESRCH)),
            Call::Signal(libc::SIGCONT, error(libc::ESRCH)),
            Call::Signal(libc::SIGKILL, error(libc::ESRCH)),
        ]);
        let process = script.process(42);
        process.send(Signal::Stop).unwrap();
        assert!(
            !process.threads_stopped(&|| false).unwrap(),
            "a running worker prevents confirmed suspension"
        );
        assert!(process.threads_stopped(&|| false).unwrap());
        process.send(Signal::Resume).unwrap();
        assert!(!process.threads_exited(&|| false).unwrap());
        process.send(Signal::Kill).unwrap();
        assert!(process.threads_exited(&|| false).unwrap());
        process.send(Signal::Stop).unwrap();
        process.send(Signal::Resume).unwrap();
        process.send(Signal::Kill).unwrap();
        script.done();
    }

    #[test]
    fn linux_process_handle_discovery_propagates_only_nonabsence_errors() {
        let (found, scanned) = scan(|| error(libc::EACCES), |_| panic!("failed listing cannot open"), |_| true, &|| {
            false
        });
        assert!(found.is_empty());
        let cause = scanned.unwrap_err();
        assert_eq!(cause.raw_os_error(), Some(libc::EACCES));
        let (found, scanned) = scan(
            || Ok(Entries::Scripted(vec![error(libc::EIO)].into_iter())),
            |_| panic!("failed entry cannot open"),
            |_| true,
            &|| false,
        );
        assert!(found.is_empty());
        let cause = scanned.unwrap_err();
        assert_eq!(cause.raw_os_error(), Some(libc::EIO));
        let (found, scanned) = scan(|| Ok(entries(&["42"])), |_| error(libc::EPERM), |_| true, &|| false);
        assert!(found.is_empty());
        let cause = scanned.unwrap_err();
        assert_eq!(cause.raw_os_error(), Some(libc::EPERM));
        let script = Script::new([Call::Read("stat", Ok(stat(42, 'R', 1, 42)))]);
        let (found, scanned) = scan(|| Ok(entries(&["42"])), |_| Ok(script.process(42)), |_| false, &|| false);
        scanned.unwrap();
        assert!(found.is_empty());
        script.done();
    }

    #[test]
    fn linux_process_handle_preserves_partial_discoveries_only_for_a_validated_parent() {
        let unreadable = Script::new([Call::Read("stat", Ok(stat(42, 'T', 1, 42))), Call::Read("stat", error(libc::EIO))]);
        let parent = unreadable.process(42);
        let (found, scanned) = parent.children_with(|| panic!("an unreadable parent cannot authorize discovery"));
        assert!(found.is_empty());
        assert_eq!(scanned.unwrap_err().raw_os_error(), Some(libc::EIO));
        unreadable.done();

        for fail_entry in [false, true] {
            let parent_script = Script::new([
                Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
                Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
                Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            ]);
            let child_script = Script::new([Call::Read("stat", Ok(stat(43, 'T', 42, 43)))]);
            let parent = parent_script.process(42);
            let tail = if fail_entry { error(libc::EIO) } else { Ok("44".into()) };
            let (found, scanned) = parent.children_with(|| {
                scan(
                    || Ok(Entries::Scripted(vec![Ok("43".into()), tail].into_iter())),
                    |id| match id {
                        43 => Ok(child_script.process(43)),
                        44 => error(libc::EIO),
                        _ => panic!("unexpected process open"),
                    },
                    |process| process.parent() == 42,
                    &|| false,
                )
            });
            assert_eq!(found.iter().map(Process::id).collect::<Vec<_>>(), [43]);
            assert_eq!(scanned.unwrap_err().raw_os_error(), Some(libc::EIO));
            parent_script.done();
            child_script.done();
        }

        for (revalidation, expected_kind, expected_os_error) in [
            (error(libc::ESRCH), io::ErrorKind::Other, None),
            (error(libc::EACCES), io::ErrorKind::PermissionDenied, Some(libc::EACCES)),
        ] {
            let parent_script = Script::new([
                Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
                Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
                Call::Read("stat", revalidation),
            ]);
            let child_script = Script::new([Call::Read("stat", Ok(stat(43, 'T', 42, 43)))]);
            let parent = parent_script.process(42);
            let (found, scanned) = parent.children_with(|| (vec![child_script.process(43)], error(libc::EIO)));
            assert!(found.is_empty(), "unvalidated ancestry must not authorize signalling");
            let cause = scanned.unwrap_err();
            assert_eq!(cause.kind(), expected_kind);
            assert_eq!(cause.raw_os_error(), expected_os_error);
            if expected_os_error.is_none() {
                assert_eq!(cause.to_string(), "the retained parent disappeared during child discovery");
            }
            parent_script.done();
            child_script.done();
        }
    }

    #[test]
    fn linux_process_handle_cancellation_preserves_only_validated_partial_discoveries() {
        let cancelled = Cell::new(false);
        let parent_script = Script::new([
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
        ]);
        let parent = parent_script.process(42);
        let child_script = Script::new([Call::Read("stat", Ok(stat(43, 'T', 42, 43)))]);
        let (found, result) = parent.children_with(|| {
            scan(
                || Ok(entries(&["43", "44"])),
                |id| {
                    assert_eq!(id, 43, "cancel before opening another entry");
                    let process = child_script.process(id);
                    cancelled.set(true);
                    Ok(process)
                },
                |_| true,
                &|| cancelled.get(),
            )
        });
        assert_eq!(found.iter().map(Process::id).collect::<Vec<_>>(), [43]);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        parent_script.done();
        child_script.done();
        let (found, result) = parent.children(&|| true);
        assert!(found.is_empty());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        parent_script.done();
        let (found, result) = Process::members(10, &|| true);
        assert!(found.is_empty());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn linux_process_handle_cancellation_stops_before_new_reads_and_task_entries() {
        let script = Script::new([]);
        let opened = Cell::new(false);
        let cause = Process::open_with(
            42,
            |_| {
                opened.set(true);
                Ok(Directory::Scripted(script.clone()))
            },
            &|| opened.get(),
        )
        .unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::Interrupted);
        assert!(opened.get());
        script.done();
        assert_eq!(Process::open(42, &|| true).unwrap_err().kind(), io::ErrorKind::Interrupted);
        let checks = Cell::new(0);
        let (found, result) = scan(
            || Ok(entries(&["42"])),
            |_| panic!("cancel before opening the returned directory entry"),
            |_| true,
            &|| {
                checks.set(checks.get() + 1);
                checks.get() == 3
            },
        );
        assert!(found.is_empty());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(checks.get(), 3);

        let script = Script::new([
            Call::Read("stat", Ok(stat(42, 'T', 1, 42))),
            Call::Tasks(Ok(vec![Ok("42".into()), error(libc::EIO)])),
            Call::Read("task/42/stat", Ok(stat(42, 'T', 1, 42))),
        ]);
        let process = script.process(42);
        let checks = Cell::new(0);
        let cause = process
            .threads_stopped(&|| {
                checks.set(checks.get() + 1);
                checks.get() == 4
            })
            .unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::Interrupted);
        assert_eq!(checks.get(), 4);
        script.done();
        assert_eq!(process.threads_exited(&|| true).unwrap_err().kind(), io::ErrorKind::Interrupted);
        script.done();
    }
}
