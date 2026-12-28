// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Host abstraction: where output goes and what the environment can cope with.
//!
//! Every piece of output the tool produces flows through the [`Host`] trait so that commands are
//! testable without process spawning or stdout capture. Test implementations buffer the two
//! streams and optionally simulate terminal width and color.

use core::str;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

use tempfile::TempDir;

/// The world outside the tool: where output goes, and what it can cope with.
///
/// Everything the tool prints goes through this trait, which is what makes the tool testable. A
/// command that writes to `println!` can only be tested by running a process and reading its
/// output, so in practice it is tested by reading its source and hoping; a command that writes
/// through a host can be driven from a unit test and its output asserted on directly.
pub trait Host {
    /// Where results go.
    fn out(&mut self) -> &mut dyn Write;

    /// Where problems go.
    fn err(&mut self) -> &mut dyn Write;

    /// How wide the terminal is, if output is going to one.
    fn terminal_width(&self) -> Option<usize>;

    /// Whether to color the output.
    fn use_color(&self) -> bool;

    /// The next line the user types, without its newline.
    ///
    /// `None` means there is nobody to ask — input is a pipe, or it has ended — which is a
    /// different answer from an empty line, and the difference matters: a command that treats the
    /// end of input as "yes" will rewrite a repository the moment it is run from a script.
    ///
    /// # Errors
    ///
    /// Fails if the input stream does.
    fn ask(&mut self) -> io::Result<Option<String>>;

    // #[gamma::skip(fn_value.ok, tag = "outofmem", reason = "An endless stream of identical choices keeps interactive prompts asking forever, buffering their output until memory runs out. The selector also covers the Ok(None) variant, which end-of-input tests otherwise kill.")]
    /// The next single choice the user makes.
    ///
    /// Terminal hosts may read one key without waiting for Enter. The default keeps line-oriented
    /// hosts and scripted tests compatible with interactive prompts.
    ///
    /// # Errors
    ///
    /// Fails if the input stream does.
    fn choose(&mut self) -> io::Result<Option<String>> {
        self.ask()
    }

    /// Where results that outlive a run, such as the findings cache, are kept.
    ///
    /// `None`, the default, keeps nothing between runs, so a host that does not choose a
    /// directory never touches the user's cache.
    fn cache_directory(&self) -> Option<PathBuf> {
        None
    }

    /// Where writers keep the locks that stop two runs from interleaving their writes to one file.
    ///
    /// Runs exclude one another only when they agree on this directory, so a host that writes on
    /// the user's behalf names the same one every time. `None`, the default, keeps the locks in a
    /// private namespace in the system temporary directory.
    fn lock_directory(&self) -> Option<PathBuf> {
        None
    }
}

/// The user's cache directory, for hosts that run on the user's behalf.
#[must_use]
// #[gamma::skip(fn_value.none, tag = "native-boundary", reason = "This returns the real user cache directory, which tests must not read or write; tests inject their own directory through BufferHost instead.")]
pub fn user_cache_directory() -> Option<PathBuf> {
    dirs::cache_dir()
}

/// A host that keeps everything written to it, for tests.
#[derive(Debug, Default)]
pub struct BufferHost {
    out: Vec<u8>,
    err: Vec<u8>,
    width: Option<usize>,
    color: bool,
    cache_directory: Option<PathBuf>,
    lock_directory: Option<PathBuf>,
    owned_locks: OwnedLockDirectory,

    /// What the user will say, in the order they will say it. Exhausting it means there is nobody
    /// left to ask, which is what a test of the non-interactive path wants by default.
    answers: VecDeque<String>,
}

impl BufferHost {
    /// A host with no terminal and no color, which is what a test wants by default.
    #[must_use]
    // #[gamma::skip(fn_value.default, tag = "equivalent", reason = "The body is already Self::default(); replacing it with Default::default() constructs the same value.")]
    pub fn new() -> Self {
        Self::default()
    }

    /// The same host, pretending to be a terminal of the given width.
    #[must_use]
    pub const fn with_terminal_width(mut self, width: usize) -> Self {
        self.width = Some(width);
        self
    }

    /// The same host, with color turned on.
    #[must_use]
    pub const fn with_color(mut self, color: bool) -> Self {
        self.color = color;
        self
    }

    /// The same host, keeping results between runs in `directory`.
    #[must_use]
    pub fn with_cache_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.cache_directory = Some(directory.into());
        self
    }

    /// The same host, keeping its writers' locks in `directory`.
    ///
    /// Without one, the host keeps them in a directory of its own, so that a test neither shares
    /// locks with the user's runs nor with other tests unless it names a directory for both.
    #[must_use]
    pub fn with_lock_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.lock_directory = Some(directory.into());
        self
    }

    /// The same host, with the answers the user will give when asked, in order.
    #[must_use]
    pub fn with_answers<I, S>(mut self, answers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.answers = answers.into_iter().map(Into::into).collect();
        self
    }

    /// What has been written to the output stream.
    ///
    /// Output is not required to be UTF-8 by the trait, but everything this tool writes is, so a
    /// test that finds otherwise has found a bug worth failing on.
    #[must_use]
    pub fn output(&self) -> &str {
        str::from_utf8(&self.out).expect("everything the tool writes is UTF-8 text, so other bytes mean the code that wrote them has a bug")
    }

    /// What has been written to the error stream.
    #[must_use]
    pub fn errors(&self) -> &str {
        str::from_utf8(&self.err).expect("everything the tool writes is UTF-8 text, so other bytes mean the code that wrote them has a bug")
    }
}

impl Host for BufferHost {
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }

    fn terminal_width(&self) -> Option<usize> {
        self.width
    }

    fn use_color(&self) -> bool {
        self.color
    }

    // #[gamma::skip(fn_value.ok, tag = "outofmem", reason = "A scripted host that never runs out of answers keeps interactive prompts asking forever, buffering their output until memory runs out. The selector also covers the Ok(None) variant, which end-of-input tests otherwise kill.")]
    fn ask(&mut self) -> io::Result<Option<String>> {
        Ok(self.answers.pop_front())
    }

    fn cache_directory(&self) -> Option<PathBuf> {
        self.cache_directory.clone()
    }

    fn lock_directory(&self) -> Option<PathBuf> {
        self.lock_directory.clone().or_else(|| self.owned_locks.path())
    }
}

/// A lock directory a test host creates on first use and removes when it is dropped.
#[derive(Debug, Default)]
pub(crate) struct OwnedLockDirectory(OnceLock<Option<TempDir>>);

impl OwnedLockDirectory {
    /// A directory that does not exist until it is first asked for.
    #[cfg(test)]
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    /// The directory, or `None` when it could not be created, in which case writers fall back to
    /// the temporary namespace rather than failing the test for an unrelated reason.
    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.0
            .get_or_init(|| TempDir::new().ok())
            .as_ref()
            .map(|directory| directory.path().to_path_buf())
    }
}

/// A host whose streams break, for the paths that only run when writing fails.
///
/// Output going to a closed pipe is the ordinary case this stands in for — `spellotron check | head`
/// does it every time — and the code that reports a write failure is otherwise unreachable from a
/// test, because a `Vec<u8>` never refuses anything.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct BrokenHost {
    out: Broken,
    err: Broken,
    asking_fails: bool,
    locks: OwnedLockDirectory,
}

/// A stream that accepts a fixed number of bytes and then refuses everything.
#[cfg(test)]
#[derive(Debug)]
struct Broken {
    remaining: usize,
}

#[cfg(test)]
impl Write for Broken {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the stream is closed"));
        }

        let taken = buf.len().min(self.remaining);
        self.remaining -= taken;

        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.remaining == 0 {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the stream is closed"));
        }

        Ok(())
    }
}

#[cfg(test)]
impl Default for BrokenHost {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl BrokenHost {
    /// A host that refuses the very first byte written to either stream.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            out: Broken { remaining: 0 },
            err: Broken { remaining: 0 },
            asking_fails: false,
            locks: OwnedLockDirectory::new(),
        }
    }

    /// A host whose output survives `bytes` bytes and then breaks.
    ///
    /// Useful for reaching the failure in the middle of a report rather than at its first line,
    /// which is where a partially written file or a half-drawn finding would come from.
    #[must_use]
    pub(crate) const fn after(bytes: usize) -> Self {
        Self {
            out: Broken { remaining: bytes },
            err: Broken { remaining: usize::MAX },
            asking_fails: false,
            locks: OwnedLockDirectory::new(),
        }
    }

    /// A host whose results are accepted and whose complaints are refused.
    ///
    /// The shape `spellotron check 2>/dev/null` has when the reader of standard error goes away:
    /// the report lands and the note after it does not.
    #[must_use]
    pub(crate) const fn with_broken_errors() -> Self {
        Self {
            out: Broken { remaining: usize::MAX },
            err: Broken { remaining: 0 },
            asking_fails: false,
            locks: OwnedLockDirectory::new(),
        }
    }

    /// A host whose results are accepted and whose error stream survives `bytes` bytes.
    #[must_use]
    pub(crate) const fn errors_after(bytes: usize) -> Self {
        Self {
            out: Broken { remaining: usize::MAX },
            err: Broken { remaining: bytes },
            asking_fails: false,
            locks: OwnedLockDirectory::new(),
        }
    }

    /// The same host, but asking the user fails too.
    #[must_use]
    pub(crate) const fn with_failing_input(mut self) -> Self {
        self.asking_fails = true;
        self
    }
}

#[cfg(test)]
impl Host for BrokenHost {
    fn out(&mut self) -> &mut dyn Write {
        &mut self.out
    }

    fn err(&mut self) -> &mut dyn Write {
        &mut self.err
    }

    fn terminal_width(&self) -> Option<usize> {
        None
    }

    fn use_color(&self) -> bool {
        false
    }

    fn ask(&mut self) -> io::Result<Option<String>> {
        if self.asking_fails {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the terminal went away"));
        }

        Ok(None)
    }

    fn lock_directory(&self) -> Option<PathBuf> {
        self.locks.path()
    }
}

/// Writes a line to the host's output stream.
///
/// # Errors
///
/// Returns an I/O error when the output stream write fails.
pub fn writeln_out(host: &mut dyn Host, text: &str) -> io::Result<()> {
    writeln!(host.out(), "{text}")
}

/// Writes a line to the host's error stream.
///
/// # Errors
///
/// Returns an I/O error when the error stream write fails.
pub fn writeln_err(host: &mut dyn Host, text: &str) -> io::Result<()> {
    writeln!(host.err(), "{text}")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{BrokenHost, BufferHost, Host, OwnedLockDirectory, writeln_err, writeln_out};

    #[test]
    fn a_buffer_host_keeps_the_two_streams_apart() {
        // Results and problems go to different places so that piping results somewhere still
        // lets a person see what went wrong.
        let mut host = BufferHost::new();

        writeln_out(&mut host, "a result").expect("written");
        writeln_err(&mut host, "a problem").expect("written");

        assert_eq!(host.output(), "a result\n");
        assert_eq!(host.errors(), "a problem\n");
    }

    #[test]
    fn a_buffer_host_looks_like_a_pipe_by_default() {
        let host = BufferHost::new();

        assert_eq!(host.terminal_width(), None);
        assert!(!host.use_color());
    }

    #[test]
    fn a_buffer_host_can_pretend_to_be_a_terminal() {
        let host = BufferHost::new().with_terminal_width(80).with_color(true);

        assert_eq!(host.terminal_width(), Some(80));
        assert!(host.use_color());
    }

    #[test]
    fn writes_accumulate_in_order() {
        let mut host = BufferHost::new();

        writeln_out(&mut host, "first").expect("written");
        writeln_out(&mut host, "second").expect("written");

        assert_eq!(host.output(), "first\nsecond\n");
    }

    #[test]
    fn a_broken_host_refuses_both_streams_once_its_budget_is_gone() {
        // The fixture stands in for a closed pipe, and a fixture that quietly accepted writes
        // would leave every test built on it asserting nothing.
        let mut host = BrokenHost::default();

        assert!(writeln_out(&mut host, "a result").is_err());
        assert!(writeln_err(&mut host, "a problem").is_err());
        assert!(host.out().flush().is_err());
    }

    #[test]
    fn a_broken_host_accepts_what_it_was_given_room_for() {
        let mut host = BrokenHost::after(16);

        writeln_out(&mut host, "fits").expect("the budget covers this line");
        host.out().flush().expect("a stream with room left flushes");
        assert!(writeln_out(&mut host, "does not fit any more").is_err());
    }

    #[test]
    fn a_buffer_host_keeps_locks_where_it_is_told() {
        let host = BufferHost::new().with_lock_directory("chosen-locks");

        assert_eq!(host.lock_directory(), Some(PathBuf::from("chosen-locks")));
    }

    #[test]
    fn a_buffer_host_without_a_lock_directory_keeps_a_stable_one_of_its_own() {
        let host = BufferHost::new();

        let directory = host
            .lock_directory()
            .expect("a fresh temporary directory can be created for the test host");
        assert!(directory.is_dir());
        assert_eq!(host.lock_directory(), Some(directory));
    }

    #[test]
    fn an_owned_lock_directory_exists_once_asked_for() {
        let owned = OwnedLockDirectory::new();

        let directory = owned.path().expect("a fresh temporary directory can be created");
        assert!(directory.is_dir());
        assert_eq!(owned.path(), Some(directory));
    }

    #[test]
    fn a_broken_host_is_not_a_terminal_and_has_nobody_to_ask() {
        // Reports must render the same way for it as they do in a pipe, or the write failures it
        // provokes would be from a layout no real run produces.
        let mut host = BrokenHost::new();

        assert_eq!(host.terminal_width(), None);
        assert!(!host.use_color());
        assert_eq!(host.ask().expect("asking a silent host succeeds"), None);
    }
}
