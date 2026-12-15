// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Identity-bound Linux process observation and signalling.
//!
//! A retained procfs directory identifies the original process even after its numeric PID is
//! reused. Metadata is read through that directory and signals use `pidfd_send_signal`, which
//! accepts procfs process directories on Linux 5.1 and later. No numeric-PID signal fallback is
//! used. Callers establish ownership and decide when to stop, resume or kill a process.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;

/// A retained identity and the parent/group observed when it was opened.
#[derive(Debug)]
pub struct Process {
    directory: File,
    id: i32,
    parent: i32,
    group: i32,
}

impl Process {
    /// Opens a process identity and reads its parent and process group.
    ///
    /// # Errors
    ///
    /// Returns an invalid-input error for a nonpositive PID, or the procfs open/read/parse error.
    pub fn open(id: i32) -> io::Result<Self> {
        if id <= 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a process PID must be positive"));
        }
        let directory = File::open(format!("/proc/{id}"))?;
        let mut process = Self {
            directory,
            id,
            parent: 0,
            group: 0,
        };
        let stat = parse_stat(&fs::read(process.path().join("stat"))?)?;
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
        Ok(read_stat(self.path().join("stat"))?.map(|stat| stat.group))
    }

    /// Lists current members of a process group, retaining each matching identity.
    ///
    /// # Errors
    ///
    /// Returns procfs enumeration, open, read or parse errors, except for disappearing processes.
    pub fn members(group: i32) -> io::Result<Vec<Self>> {
        scan(|process| process.group == group)
    }

    /// Lists children while the caller keeps this process stopped.
    ///
    /// # Errors
    ///
    /// Returns discovery errors as for [`Self::members`]. A parent that disappears during the
    /// scan is an error: numeric parentage would no longer establish ownership.
    pub fn children(&self) -> io::Result<Vec<Self>> {
        if read_stat(self.path().join("stat"))?.is_none() {
            return Ok(Vec::new());
        }
        let children = scan(|process| process.parent == self.id)?;
        if read_stat(self.path().join("stat"))?.is_none() {
            return Err(io::Error::other("the retained parent disappeared during child discovery"));
        }
        Ok(children)
    }

    /// Requests a group stop of this process's threads, not of its process group.
    ///
    /// # Errors
    ///
    /// Returns the kernel signalling error, including unavailable or blocked `pidfd_send_signal`.
    /// An already-dead retained identity (`ESRCH`) is successfully absent.
    pub fn stop(&self) -> io::Result<()> {
        self.signal(libc::SIGSTOP)
    }

    /// Resumes this process's threads.
    ///
    /// # Errors
    ///
    /// As for [`Self::stop`].
    pub fn resume(&self) -> io::Result<()> {
        self.signal(libc::SIGCONT)
    }

    /// Kills this process's threads without signalling other members of its process group.
    ///
    /// # Errors
    ///
    /// As for [`Self::stop`].
    pub fn kill(&self) -> io::Result<()> {
        self.signal(libc::SIGKILL)
    }

    /// Whether every thread is stopped or terminal.
    ///
    /// # Errors
    ///
    /// Returns procfs enumeration/read/parse errors other than disappeared threads.
    pub fn threads_stopped(&self) -> io::Result<bool> {
        self.quiescent(false)
    }

    /// Whether every thread is terminal, even if a zombie leader still retains the PID.
    ///
    /// # Errors
    ///
    /// As for [`Self::threads_stopped`].
    pub fn threads_exited(&self) -> io::Result<bool> {
        self.quiescent(true)
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    fn signal(&self, number: libc::c_int) -> io::Result<()> {
        // SAFETY: the owned descriptor stays open throughout the call. Null siginfo and zero
        // flags request process-directed signalling without reading any caller-provided memory.
        // The kernel binds the signal to this procfs object, never to a replacement numeric PID.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.directory.as_raw_fd(),
                number,
                core::ptr::null::<libc::siginfo_t>(),
                0_u32,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let cause = io::Error::last_os_error();
        if cause.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(cause)
        }
    }

    fn quiescent(&self, dead: bool) -> io::Result<bool> {
        let tasks = match fs::read_dir(self.path().join("task")) {
            Ok(tasks) => tasks,
            Err(cause) if absent(&cause) => return Ok(true),
            Err(cause) => return Err(cause),
        };
        for task in tasks {
            let Some(stat) = read_stat(task?.path().join("stat"))? else {
                continue;
            };
            if !matches!(stat.state, b'Z' | b'X' | b'x') && (dead || stat.state != b'T') {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn scan(mut selected: impl FnMut(&Process) -> bool) -> io::Result<Vec<Process>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(id) = entry.file_name().to_str().and_then(|name| name.parse::<i32>().ok()) else {
            continue;
        };
        match Process::open(id) {
            Ok(process) if selected(&process) => found.push(process),
            Ok(_) => {}
            Err(cause) if absent(&cause) => {}
            Err(cause) => return Err(cause),
        }
    }
    Ok(found)
}

fn absent(cause: &io::Error) -> bool {
    matches!(cause.raw_os_error(), Some(libc::ENOENT | libc::ESRCH))
}

struct Stat {
    state: u8,
    parent: i32,
    group: i32,
}

fn read_stat(path: PathBuf) -> io::Result<Option<Stat>> {
    match fs::read(path) {
        Ok(bytes) => parse_stat(&bytes).map(Some),
        Err(cause) if absent(&cause) => Ok(None),
        Err(cause) => Err(cause),
    }
}

fn parse_stat(bytes: &[u8]) -> io::Result<Stat> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed procfs process stat");
    // comm can contain whitespace, closing parentheses and non-UTF-8 bytes.
    let end = bytes.iter().rposition(|byte| *byte == b')').ok_or_else(invalid)?;
    let mut fields = bytes[end + 1..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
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
    use super::*;

    #[test]
    fn linux_process_handle_parses_parentage_after_arbitrary_comm() {
        let stat = parse_stat(b"42 (a ) b\xff) T 12 34 56 0 0").unwrap();
        assert_eq!((stat.state, stat.parent, stat.group), (b'T', 12, 34));
        for malformed in [b"42 no comm".as_slice(), b"42 (x) R 12", b"42 (x) R nope 34"] {
            assert_eq!(parse_stat(malformed).err().unwrap().kind(), io::ErrorKind::InvalidData);
        }
    }
}
