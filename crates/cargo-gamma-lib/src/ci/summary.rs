// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The Markdown written to `$GITHUB_STEP_SUMMARY`.

use core::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io;

use camino::Utf8Path;

use super::finding::{findings, relative};
use crate::HashMap;
use crate::model::{Mutant, Outcome, Summary};

/// How many under-tested files the job summary lists.
const SUMMARY_FILES: usize = 10;

/// Appends one complete panel to a GitHub step summary.
///
/// `O_APPEND` only makes each individual write append-safe. `write_all` can retry after a short
/// write, so the file lock spans the whole panel and prevents another cargo-gamma process from
/// placing its panel between those retries.
pub(crate) fn append(path: &Utf8Path, panel: &str) -> io::Result<()> {
    // #[gamma::skip(literal.bool_flip, reason = "These OpenOptions affect a real owning lock/file; checking append access without filesystem fixtures requires the deferred native-open adapter.", tag = "native-boundary")]
    let lock = OpenOptions::new().append(true).create(true).read(true).open(path)?;
    append_with_lock(&lock, panel, File::try_clone, File::lock, File::unlock)
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn append_with_lock<L, W: io::Write>(
    lock: &L,
    panel: &str,
    clone: impl FnOnce(&L) -> io::Result<W>,
    acquire: impl FnOnce(&L) -> io::Result<()>,
    unlock: impl FnOnce(&L) -> io::Result<()>,
) -> io::Result<()> {
    let mut writer = clone(lock)?;
    acquire(lock)?;
    append_unlocking(&mut writer, panel, || unlock(lock))
}

fn append_unlocking(writer: &mut impl io::Write, panel: &str, unlock: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    match writer.write_all(panel.as_bytes()) {
        Ok(()) => unlock(),
        Err(cause) => {
            let _ = unlock();

            Err(cause)
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod writer_tests {
    use std::cell::RefCell;

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Operation {
        Clone,
        Lock,
        Write(Vec<u8>),
        WriteFailed,
        Unlock,
    }

    struct ShortWriter<'a> {
        operations: &'a RefCell<Vec<Operation>>,
        fail_after_first: bool,
    }

    impl io::Write for ShortWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut operations = self.operations.borrow_mut();
            if self.fail_after_first && matches!(operations.last(), Some(Operation::Write(_))) {
                operations.push(Operation::WriteFailed);
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "short writer closed"));
            }
            let prefix = &buf[..buf.len().min(2)];
            operations.push(Operation::Write(prefix.to_vec()));
            Ok(prefix.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn append_locks_before_short_writes_and_unlocks_after_the_last_byte_or_error() {
        let lock = "original summary handle";
        for fail_after_first in [false, true] {
            let operations = RefCell::new(Vec::new());
            let result = append_with_lock(
                &lock,
                "panel",
                |original| {
                    assert!(std::ptr::eq(original, &raw const lock));
                    operations.borrow_mut().push(Operation::Clone);
                    Ok(ShortWriter {
                        operations: &operations,
                        fail_after_first,
                    })
                },
                |original| {
                    assert!(std::ptr::eq(original, &raw const lock));
                    operations.borrow_mut().push(Operation::Lock);
                    Ok(())
                },
                |original| {
                    assert!(std::ptr::eq(original, &raw const lock));
                    operations.borrow_mut().push(Operation::Unlock);
                    Ok(())
                },
            );
            let mut expected = vec![Operation::Clone, Operation::Lock, Operation::Write(b"pa".to_vec())];
            if fail_after_first {
                let cause = result.unwrap_err();
                assert_eq!(cause.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(cause.to_string(), "short writer closed");
                expected.push(Operation::WriteFailed);
            } else {
                result.unwrap();
                expected.extend([Operation::Write(b"ne".to_vec()), Operation::Write(b"l".to_vec())]);
            }
            expected.push(Operation::Unlock);
            assert_eq!(operations.into_inner(), expected);
        }
    }

    #[test]
    fn recovered_summary_clone_refusal_returns_its_exact_error_before_locking_or_appending() {
        let lock = "original summary handle";
        let mut calls = 0;
        let failure = append_with_lock(
            &lock,
            "must not append",
            |original| {
                calls += 1;
                assert!(std::ptr::eq(original, &raw const lock));
                Err::<Vec<u8>, _>(io::Error::new(io::ErrorKind::PermissionDenied, "named handle-duplication refusal"))
            },
            |_| panic!("clone failure must precede locking"),
            |_| panic!("a failed clone must not unlock"),
        )
        .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(failure.to_string(), "named handle-duplication refusal");
        assert_eq!(calls, 1);
    }

    #[test]
    fn recovered_native_summary_lock_errors_return_before_the_panel_writer_is_touched() {
        let lock = "original summary handle";
        let operations = RefCell::new(Vec::new());
        let failure = append_with_lock(
            &lock,
            "must not be written",
            |original| {
                assert!(std::ptr::eq(original, &raw const lock));
                operations.borrow_mut().push(Operation::Clone);
                Ok(ShortWriter {
                    operations: &operations,
                    fail_after_first: false,
                })
            },
            |original| {
                assert!(std::ptr::eq(original, &raw const lock));
                operations.borrow_mut().push(Operation::Lock);
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "summary lock refused"))
            },
            |_| panic!("failed lock acquisition must not unlock"),
        )
        .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(failure.to_string(), "summary lock refused");
        assert_eq!(operations.into_inner(), [Operation::Clone, Operation::Lock]);
    }

    pub(super) struct Broken;
    impl io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "summary sink closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn append_preserves_the_writer_error_even_when_unlocking_also_fails() {
        let mut unlocked = false;
        let cause = append_with_lock(
            &(),
            "panel",
            |()| Ok(Broken),
            |()| Ok(()),
            |()| {
                unlocked = true;
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "unlock denied"))
            },
        )
        .unwrap_err();
        assert!(unlocked);
        assert_eq!(cause.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(cause.to_string(), "summary sink closed");
    }
}

/// Renders the Markdown written to `$GITHUB_STEP_SUMMARY`.
///
/// This is the artifact a team actually reads every morning, so it leads with the number that
/// decides whether anyone reads further, and then spends its space on where the gaps are rather
/// than on restating the run's configuration.
#[must_use]
pub fn summary(mutants: &[Mutant], root: &Utf8Path) -> String {
    let totals = Summary::of(mutants);
    let mut text = String::from("## Mutation testing\n\n");

    // The headline is the score's own arithmetic, not a second opinion about it: the mutants
    // counted as detected are exactly `Summary::detected`: mutants rejected by a failing
    // assertion. The total is `Summary::valid`, its denominator. Timeouts and memory exhaustion
    // remain in that denominator because no assertion rejected them.
    //
    // The complement is labelled for what it counts, which is not survivors: a mutant no test
    // reaches is undetected too, and the table below lists the two separately because they ask the
    // reader to do different things — "no test links this code" and "the tests that run it did not
    // notice" are different problems. Calling the sum "survived" put a figure above a table that
    // contradicted it, with nothing on the page to explain the difference.
    let detected = totals.detected();
    let valid = totals.valid();

    let _ = writeln!(
        text,
        "**Score {:.1}%** — {detected} detected, {} not detected of {valid} mutants.\n",
        totals.score(),
        valid - detected
    );

    text.push_str("| Outcome | Count |\n|---|---:|\n");

    // Every outcome has a row, enumerated from `Outcome::ALL` rather than listed here, so the table
    // sums to the population. The ones that score nothing are here because they explain a
    // population smaller than the run: a mutant that would not compile, one that was suppressed,
    // one the build never produced and one that never ran are all absent from the number above, and
    // a reader who cannot see them reads the difference as mutants going missing — which is exactly
    // what a hand-written list did to the three outcomes it had fallen behind the enum on.
    for outcome in Outcome::ALL {
        let count = totals.count(outcome);

        if count > 0 {
            let _ = writeln!(text, "| {} | {count} |", label(outcome));
        }
    }

    let hot = under_tested(mutants, root);

    if !hot.is_empty() {
        text.push_str("\n### Where the gaps are\n\n| File | Not detected |\n|---|---:|\n");

        for (file, count) in hot {
            let _ = writeln!(text, "| {} | {count} |", cell(&file));
        }
    }

    text
}

/// How one outcome is named in the summary table.
///
/// A `match`, so a new outcome cannot reach a report without a name.
const fn label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Killed => "Killed",
        Outcome::Timeout => "Timed out",
        Outcome::OutOfMemory => "Out of memory",
        Outcome::Survived => "Survived",
        Outcome::NoCoverage => "Uncovered",
        Outcome::Flaky => "Flaky",
        Outcome::CompileError => "Unviable",
        Outcome::Ignored => "Suppressed",
        Outcome::NotBuilt => "Not built",
        Outcome::Pending => "Not run",
    }
}

/// Renders one path as a single Markdown table cell.
///
/// A file name is the one thing in this document that neither this tool nor the reader chooses, and
/// on Unix it may hold anything but a null byte and a slash — a pipe, which ends a table cell; a
/// backtick, which ends a code span; a newline, which ends the row and moves the count onto a line
/// of its own, where the table silently attributes it to some other file. A count printed beside
/// the wrong path is worse than an ugly one, so the path is escaped rather than trusted.
///
/// The escape is one-to-one, which is what "unambiguous" means here: two different paths cannot
/// render as the same cell, so a reader is never shown one file's name over another's count. The
/// backslash goes first for exactly that reason, since it is what every other escape is built out
/// of, and the delimiter that closes the code span is chosen longer than any run of backticks
/// inside it — the rule Markdown itself provides for this, and the only one that works for every
/// input.
fn cell(path: &str) -> String {
    let escaped = escape(path);
    let fence = "`".repeat(longest_run(&escaped) + 1);

    // A code span drops one space from each end when it has one at both, and cannot be empty at
    // all, so anything that starts or ends with a space or a backtick is given a pair of its own to
    // lose. Without it `` ` a ` `` and `` `a` `` are the same cell for two different files.
    let padding = if escaped.is_empty()
        || escaped.starts_with(
            // #[gamma::skip(collection.reverse_array, reason = "The character array is a pattern membership set; reversing its order leaves every match unchanged.", tag = "equivalent")]
            ['`', ' '],
        )
        || escaped.ends_with(
            // #[gamma::skip(collection.reverse_array, reason = "The character array is a pattern membership set; reversing its order leaves every match unchanged.", tag = "equivalent")]
            ['`', ' '],
        ) {
        " "
    } else {
        ""
    };

    format!("{fence}{padding}{escaped}{padding}{fence}")
}

/// Rewrites the characters that cannot survive a table row, so that no two paths collide.
///
/// A pipe is escaped the way GitHub's tables specify, which is understood before the row is split
/// into cells and so works inside a code span as well as outside one. The rest are control
/// characters, which have no Markdown spelling at all: they are written as the escapes a Rust or C
/// programmer already reads, and the backslash that introduces them is escaped first so that the
/// mapping can be undone — a path holding the two characters `\` and `n` has to stay distinct from
/// one holding a newline.
fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());

    for character in path.chars() {
        match character {
            '\\' => out.push_str(r"\\"),
            '|' => out.push_str(r"\|"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            other if other.is_control() => {
                let _ = write!(out, r"\u{{{:04x}}}", u32::from(other));
            }
            other => out.push(other),
        }
    }

    out
}

/// The longest run of backticks in a string, which is what a code span around it has to beat.
fn longest_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;

    for character in text.chars() {
        if character == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }

    longest
}

/// The files with the most survivors, worst first.
fn under_tested(mutants: &[Mutant], root: &Utf8Path) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::default();

    for mutant in findings(mutants) {
        *counts.entry(relative(&mutant.file, root)).or_default() += 1;
    }

    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();

    // Ties broken by path so a summary is reproducible run to run; an unstable order turns every
    // morning's table into a diff nobody can read.
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    ranked.truncate(SUMMARY_FILES);
    ranked
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[cfg(feature = "system-tests")]
    use core::time::Duration;
    #[cfg(feature = "system-tests")]
    use std::io::Write as _;
    #[cfg(feature = "system-tests")]
    use std::process::{Child, Command, ExitStatus};
    #[cfg(feature = "system-tests")]
    use std::time::Instant;
    #[cfg(feature = "system-tests")]
    use std::{env, fs, thread};

    #[cfg(feature = "system-tests")]
    use camino::Utf8PathBuf;

    use super::*;
    use crate::testing::ci_fixture::{mutant, root};

    #[cfg(feature = "system-tests")]
    const WRITER_ROOT: &str = "CARGO_GAMMA_SUMMARY_WRITER_ROOT";
    #[cfg(feature = "system-tests")]
    const WRITER_ROLE: &str = "CARGO_GAMMA_SUMMARY_WRITER_ROLE";
    #[cfg(feature = "system-tests")]
    const WRITER_TEST: &str = "ci::summary::tests::concurrent_short_writes_keep_each_summary_panel_contiguous";
    #[cfg(feature = "system-tests")]
    const PANEL_A: &str = "<!-- A -->\nfirst complete panel\n<!-- /A -->\n";
    #[cfg(feature = "system-tests")]
    const PANEL_B: &str = "<!-- B -->\nsecond complete panel\n<!-- /B -->\n";
    #[cfg(feature = "system-tests")]
    const PHASE_TIMEOUT: Duration = Duration::from_secs(30);
    #[cfg(feature = "system-tests")]
    const POLL: Duration = Duration::from_millis(5);

    #[test]
    fn survivor_markdown_cell_boundaries_and_controls_have_exact_spellings() {
        for (input, expected) in [
            ("", "`  `"),
            ("a", "`a`"),
            (" a", "`  a `"),
            ("a ", "` a  `"),
            ("`a", "`` `a ``"),
            ("a`", "`` a` ``"),
            ("a`b", "``a`b``"),
            ("x", "`x`"),
            ("a|b", r"`a\|b`"),
            ("a\n\r\tb", r"`a\n\r\tb`"),
            ("a\0\u{1b}\u{7f}b", r"`a\u{0000}\u{001b}\u{007f}b`"),
            (r"a\n", r"`a\\n`"),
        ] {
            assert_eq!(cell(input), expected, "{input:?}");
        }
        assert!(summary(&[], &root()).starts_with("## Mutation testing\n\n**Score"));
    }

    #[test]
    fn survivor_gap_ranking_keeps_exactly_ten_of_eleven_files() {
        let mutants: Vec<_> = (0..11)
            .map(|index| mutant(&format!("/w/src/f{index:02}.rs"), index + 1, "m", Outcome::Survived))
            .collect();
        let ranked = under_tested(&mutants, &root());
        assert_eq!(ranked.len(), 10);
        assert_eq!(ranked.first(), Some(&("src/f00.rs".to_owned(), 1)));
        assert_eq!(ranked.last(), Some(&("src/f09.rs".to_owned(), 1)));
        assert!(!ranked.iter().any(|(path, _)| path == "src/f10.rs"));
    }

    #[test]
    #[cfg(feature = "system-tests")]
    fn survivor_append_returns_the_writer_error_and_releases_the_lock() {
        use super::writer_tests::Broken;
        let directory = crate::testing::workdir("summary-writer-error-");
        let path = directory.path().join("summary");
        let lock = OpenOptions::new().create(true).append(true).read(true).open(&path).unwrap();
        let cause = append_with_lock(&lock, "panel", |_| Ok(Broken), File::lock, File::unlock).unwrap_err();
        assert_eq!(cause.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(cause.to_string(), "summary sink closed");
        let other = OpenOptions::new().append(true).read(true).open(&path).unwrap();
        other.try_lock().expect("failed append must release its lock");
        other.unlock().unwrap();
    }

    #[cfg(feature = "system-tests")]
    struct PausingWriter<'a> {
        file: File,
        gate: Option<&'a Utf8Path>,
    }

    #[cfg(feature = "system-tests")]
    impl io::Write for PausingWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(root) = self.gate.take() {
                let written = self.file.write(&buf[..1])?;
                assert!(written > 0 && written < buf.len(), "A must acknowledge a proper prefix");
                fs::write(root.join("a-partial"), [])?;
                wait_for_release(root)?;
                Ok(written)
            } else {
                self.file.write(buf)
            }
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    #[cfg(feature = "system-tests")]
    fn wait_for_release(root: &Utf8Path) -> io::Result<()> {
        let deadline = Instant::now() + PHASE_TIMEOUT * 3;
        while !root.join("release").try_exists()? {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "summary writer never received parent release",
                ));
            }
            thread::sleep(POLL);
        }
        Ok(())
    }

    #[cfg(feature = "system-tests")]
    fn child_writer(root: &Utf8Path, role: &str) -> io::Result<()> {
        let path = root.join("summary.md");
        if role == "a" {
            let lock = OpenOptions::new().append(true).create(true).read(true).open(&path)?;
            append_with_lock(
                &lock,
                PANEL_A,
                |lock| {
                    Ok(PausingWriter {
                        file: lock.try_clone()?,
                        gate: Some(root),
                    })
                },
                File::lock,
                File::unlock,
            )
        } else if role == "b" {
            let probe = OpenOptions::new().append(true).read(true).open(&path)?;
            let result = probe.try_lock();
            assert!(
                matches!(result, Err(std::fs::TryLockError::WouldBlock)),
                "B expected WouldBlock while A holds the native lock: {result:?}"
            );
            drop(probe);
            fs::write(root.join("b-contended"), [])?;
            append(&path, PANEL_B)
        } else {
            assert!(matches!(role, "parked-a" | "parked-b"), "unknown writer role: {role}");
            fs::write(root.join(role), [])?;
            wait_for_release(root)
        }
    }

    #[cfg(feature = "system-tests")]
    struct Writers<'a> {
        children: [Option<Child>; 2],
        reaped: &'a mut [Option<ExitStatus>; 2],
    }

    #[cfg(feature = "system-tests")]
    impl<'a> Writers<'a> {
        const fn new(reaped: &'a mut [Option<ExitStatus>; 2]) -> Self {
            Self {
                children: [None, None],
                reaped,
            }
        }

        fn start(&mut self, slot: usize, root: &Utf8Path, role: &str) {
            assert!(self.children[slot].is_none());
            self.children[slot] = Some(
                Command::new(env::current_exe().expect("the test executable is known"))
                    .args(["--exact", WRITER_TEST, "--nocapture"])
                    .env(WRITER_ROOT, root)
                    .env(WRITER_ROLE, role)
                    .spawn()
                    .unwrap_or_else(|cause| panic!("start summary writer {role}: {cause}")),
            );
        }

        fn poll(&mut self, slot: usize) -> io::Result<Option<ExitStatus>> {
            if let Some(child) = &mut self.children[slot]
                && self.reaped[slot].is_none()
            {
                self.reaped[slot] = child.try_wait()?;
            }
            Ok(self.reaped[slot])
        }

        fn await_ack(&mut self, root: &Utf8Path, phase: &str, timeout: Duration) -> io::Result<()> {
            let deadline = Instant::now() + timeout;
            loop {
                for slot in 0..self.children.len() {
                    if let Some(status) = self.poll(slot)? {
                        return Err(io::Error::other(format!("{phase}: writer {slot} exited early: {status}")));
                    }
                }
                if root.join(phase).try_exists()? {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, format!("waiting for {phase}")));
                }
                thread::sleep(POLL);
            }
        }

        fn await_success(&mut self, writer: usize) {
            let deadline = Instant::now() + PHASE_TIMEOUT;
            loop {
                for slot in 0..self.children.len() {
                    if let Some(status) = self.poll(slot).expect("poll summary writer exit") {
                        assert!(status.success(), "writer {slot} failed after release: {status}");
                    }
                }
                if self.reaped[writer].is_some() {
                    return;
                }
                assert!(Instant::now() < deadline, "timed out waiting for writer {writer} after release");
                thread::sleep(POLL);
            }
        }
    }

    #[cfg(feature = "system-tests")]
    impl Drop for Writers<'_> {
        fn drop(&mut self) {
            for (child, reaped) in self.children.iter_mut().zip(self.reaped.iter()) {
                if let Some(child) = child
                    && reaped.is_none()
                {
                    let _ = child.kill();
                }
            }
            for slot in 0..self.children.len() {
                if self.children[slot].is_none() {
                    continue;
                }
                let deadline = Instant::now() + PHASE_TIMEOUT;
                while !matches!(self.poll(slot), Ok(Some(_))) {
                    if Instant::now() >= deadline {
                        let _ = writeln!(io::stderr(), "could not reap summary writer {slot} after termination");
                        break;
                    }
                    thread::sleep(POLL);
                }
            }
        }
    }

    #[test]
    #[cfg(feature = "system-tests")]
    fn concurrent_short_writes_keep_each_summary_panel_contiguous() {
        if let Some(root) = env::var_os(WRITER_ROOT) {
            let root = Utf8PathBuf::from_path_buf(root.into()).expect("the test directory is UTF-8");
            let role = env::var(WRITER_ROLE).expect("the parent selects the writer role");
            child_writer(&root, &role).unwrap_or_else(|cause| panic!("summary writer {role}: {cause}"));
            return;
        }

        let directory = crate::testing::workdir("ci-summary-lock-");
        let root = Utf8Path::from_path(directory.path()).expect("the test directory is UTF-8");
        let mut reaped = [None, None];
        let mut writers = Writers::new(&mut reaped);
        writers.start(0, root, "a");
        writers.await_ack(root, "a-partial", PHASE_TIMEOUT).unwrap();
        writers.start(1, root, "b");
        writers.await_ack(root, "b-contended", PHASE_TIMEOUT).unwrap();
        fs::write(root.join("release"), []).expect("release A only after B proved contention");
        writers.await_success(0);
        writers.await_success(1);
        drop(writers);

        let written = fs::read(root.join("summary.md")).expect("read the completed summary");
        assert_eq!(written, format!("{PANEL_A}{PANEL_B}").as_bytes());
    }

    #[test]
    #[cfg(feature = "system-tests")]
    fn summary_writer_cleanup_reaps_all_started_children_after_timeout_or_unwind() {
        for unwind in [false, true] {
            let directory = crate::testing::workdir("ci-summary-cleanup-");
            let root = Utf8Path::from_path(directory.path()).expect("the test directory is UTF-8");
            let mut reaped = [None, None];
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut writers = Writers::new(&mut reaped);
                writers.start(0, root, "parked-a");
                writers.await_ack(root, "parked-a", PHASE_TIMEOUT).unwrap();
                assert!(!unwind, "injected unwind before releasing writers");
                writers.start(1, root, "parked-b");
                writers.await_ack(root, "parked-b", PHASE_TIMEOUT).unwrap();
                writers.await_ack(root, "missing-ack", Duration::ZERO)
            }));
            if unwind {
                let panic = result.unwrap_err();
                assert_eq!(
                    panic.downcast_ref::<&str>().copied(),
                    Some("injected unwind before releasing writers")
                );
                assert!(reaped[1].is_none(), "{reaped:?}");
            } else {
                let cause = result.unwrap().unwrap_err();
                assert_eq!(cause.kind(), io::ErrorKind::TimedOut);
                assert_eq!(cause.to_string(), "waiting for missing-ack");
                assert!(reaped[1].is_some_and(|status| !status.success()), "{reaped:?}");
            }
            assert!(reaped[0].is_some_and(|status| !status.success()), "{reaped:?}");
        }
    }

    /// How many cells a Markdown reader finds in a table row.
    ///
    /// Cells are split on pipes before anything else is parsed, so a code span does not protect one
    /// and only a backslash does — and a backslash escapes whatever follows it, including another
    /// backslash, which is why an escape that left those alone could still hide an active pipe.
    fn cells(row: &str) -> usize {
        let mut count = 1;
        let mut characters = row.chars();

        while let Some(character) = characters.next() {
            match character {
                '\\' => {
                    let _ = characters.next();
                }
                '|' => count += 1,
                _other => {}
            }
        }

        count
    }

    /// The rows of the file table, which is the only place a path is rendered.
    ///
    /// Taken from below the table's separator so that the outcome table above, whose rows are the
    /// same shape, cannot stand in for the row under test.
    fn file_rows(text: &str) -> Vec<String> {
        let (_, gaps) = text.split_once("### Where the gaps are").expect("a file table");

        gaps.lines()
            .skip_while(|line| !line.starts_with("|---"))
            .skip(1)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_summary_leads_with_the_score() {
        let mutants = vec![
            mutant("/w/src/a.rs", 1, "relational.gt_to_ge", Outcome::Killed),
            mutant("/w/src/a.rs", 2, "relational.gt_to_ge", Outcome::Survived),
        ];

        let text = summary(&mutants, &root());

        assert!(text.contains("**Score 50.0%**"), "{text}");
        assert!(text.contains("| Killed | 1 |"), "{text}");
        assert!(text.contains("| Survived | 1 |"), "{text}");
    }

    #[test]
    fn an_empty_outcome_is_left_out_of_the_summary_table() {
        let mutants = vec![mutant("/w/src/a.rs", 1, "relational.gt_to_ge", Outcome::Killed)];
        let text = summary(&mutants, &root());

        assert!(!text.contains("Unviable"), "{text}");
        assert!(!text.contains("Where the gaps are"), "{text}");
    }

    /// Resource exhaustion remains in the denominator and out of the numerator.
    ///
    /// The population is deliberately lopsided — every scoring outcome a different size — so that
    /// dropping any one from the denominator changes a number this test names. Detected is the 3
    /// assertion kills; valid also includes 2 timeouts, 4 out-of-memory verdicts, 1 survivor and 5
    /// uncovered mutants, for a 20.0% score.
    #[test]
    fn the_headline_and_the_table_account_for_a_memory_kill() {
        let mut mutants = Vec::new();

        for (outcome, many) in [
            (Outcome::Killed, 3),
            (Outcome::Timeout, 2),
            (Outcome::OutOfMemory, 4),
            (Outcome::Survived, 1),
            (Outcome::NoCoverage, 5),
            (Outcome::CompileError, 6),
            (Outcome::Ignored, 7),
        ] {
            for line in 0..many {
                mutants.push(mutant("/w/src/a.rs", line + 1, "relational.gt_to_ge", outcome));
            }
        }

        let totals = Summary::of(&mutants);
        let text = summary(&mutants, &root());

        // The headline is the score's own arithmetic, so it reconciles with the score printed in
        // front of it and with what the console reports for the same run. Its second figure is the
        // score's complement, which includes resource exhaustion, the survivor and uncovered
        // mutants, so it is labelled for that union rather than any one outcome.
        assert!(
            text.contains("**Score 20.0%** — 3 detected, 12 not detected of 15 mutants."),
            "{text}"
        );
        assert_eq!(totals.detected(), 3);
        assert_eq!(totals.valid(), 15);
        assert_eq!(totals.survived, 1, "the headline's 6 must not be readable as survivors");

        assert!(text.contains("| Killed | 3 |"), "{text}");
        assert!(text.contains("| Timed out | 2 |"), "{text}");
        assert!(text.contains("| Out of memory | 4 |"), "{text}");
        assert!(text.contains("| Survived | 1 |"), "{text}");
        assert!(text.contains("| Uncovered | 5 |"), "{text}");

        // Every row that scores adds up to the headline, and so to the score above it.
        let scoring = [("Killed", 3)];
        let detected: u32 = scoring
            .iter()
            .filter(|(label, _)| text.contains(&format!("| {label} | ")))
            .map(|(_, count)| count)
            .sum();

        assert_eq!(detected, totals.detected(), "the killed rows must sum to the headline: {text}");
    }

    /// A run with nothing but memory exhaustion scores zero because no assertion killed it.
    #[test]
    fn a_memory_kill_is_the_whole_breakdown_when_it_is_the_whole_run() {
        let mutants = vec![mutant("/w/src/a.rs", 1, "relational.gt_to_ge", Outcome::OutOfMemory)];
        let text = summary(&mutants, &root());

        assert!(text.contains("**Score 0.0%** — 0 detected, 1 not detected of 1 mutants."), "{text}");
        assert!(text.contains("| Out of memory | 1 |"), "{text}");
    }

    /// The headline's complement counts uncovered mutants as well as survivors, so nothing on the
    /// page may call it survivors.
    ///
    /// The two are separate rows in the table directly beneath, and separate on purpose: "no test
    /// links this code" and "the tests that run it did not notice" send a reader to do different
    /// things. A figure labelled `survived` that disagrees with the `Survived` row two lines below
    /// leaves the reader with no way to tell which number is wrong.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn no_figure_in_the_summary_labels_uncovered_mutants_as_survivors() {
        let mut mutants = vec![mutant("/w/src/a.rs", 1, "relational.gt_to_ge", Outcome::Survived)];

        for line in 0..5 {
            mutants.push(mutant("/w/src/b.rs", line + 2, "relational.gt_to_ge", Outcome::NoCoverage));
        }

        let totals = Summary::of(&mutants);
        let text = summary(&mutants, &root());

        assert_eq!(totals.survived, 1);
        assert_eq!(totals.valid() - totals.detected(), 6);

        // Every count the document states against the word "survived", wherever it appears, has to
        // be the number of survivors.
        let figures: Vec<&str> = text.split(" survived").collect();

        for figure in figures.iter().take(figures.len().saturating_sub(1)) {
            let count: u32 = figure
                .rsplit(|character: char| !character.is_ascii_digit())
                .next()
                .expect("a split always yields one part")
                .parse()
                .expect("every figure printed beside `survived` is a count");

            assert_eq!(count, totals.survived, "`{count} survived` is not the survivor count: {text}");
        }

        assert!(text.contains("6 not detected"), "{text}");
        assert!(text.contains("| Survived | 1 |"), "{text}");
        assert!(text.contains("| Uncovered | 5 |"), "{text}");
    }

    /// Every mutant in the run is in the table, whatever became of it.
    ///
    /// The table carries no score, so an omission does not move a number — it makes the rows stop
    /// adding up to the run, and a reader cannot tell a category nobody listed from mutants that
    /// went missing. One of each outcome, with distinct multiplicities so a row reading the wrong
    /// counter fails as loudly as a row that is absent.
    #[test]
    fn the_summary_table_accounts_for_every_mutant_in_the_run() {
        let mut mutants = Vec::new();

        for (index, outcome) in Outcome::ALL.into_iter().enumerate() {
            for line in 0..=index {
                mutants.push(mutant("/w/src/a.rs", line + 1, "relational.gt_to_ge", outcome));
            }
        }

        let totals = Summary::of(&mutants);
        let text = summary(&mutants, &root());

        let counted: usize = text
            .lines()
            .skip_while(|line| !line.starts_with("| Outcome |"))
            .skip(2)
            .take_while(|line| line.starts_with('|'))
            .map(|line| {
                line.trim_matches('|')
                    .split('|')
                    .nth(1)
                    .expect("an outcome row states a count")
                    .trim()
                    .parse::<usize>()
                    .expect("an outcome row's count is a number")
            })
            .sum();

        assert_eq!(counted, mutants.len(), "the table must account for every mutant: {text}");

        for outcome in Outcome::ALL {
            let count = totals.count(outcome);

            assert!(
                text.contains(&format!("| {} | {count} |", label(outcome))),
                "{outcome} is missing from the table: {text}"
            );
        }
    }

    #[test]
    fn the_summary_ranks_files_by_survivors() {
        let mut mutants = vec![mutant("/w/src/a.rs", 1, "relational.gt_to_ge", Outcome::Survived)];

        for line in 0..3 {
            mutants.push(mutant("/w/src/b.rs", line + 1, "relational.gt_to_ge", Outcome::Survived));
        }

        let ranked = under_tested(&mutants, &root());

        assert_eq!(ranked, vec![("src/b.rs".to_owned(), 3), ("src/a.rs".to_owned(), 1)]);
    }

    #[test]
    fn files_with_the_same_count_are_ordered_by_path() {
        let mutants = vec![
            mutant("/w/src/z.rs", 1, "relational.gt_to_ge", Outcome::Survived),
            mutant("/w/src/a.rs", 1, "relational.gt_to_ge", Outcome::Survived),
        ];

        let ranked = under_tested(&mutants, &root());

        assert_eq!(ranked[0].0, "src/a.rs");
    }

    /// An ordinary path is rendered as it always was: a plain code span, with nothing escaped.
    #[test]
    fn an_ordinary_path_is_left_alone() {
        assert_eq!(cell("src/lib.rs"), "`src/lib.rs`");
    }

    /// Each of these characters is legal in a Unix file name and each ends something in Markdown.
    /// The row stays two cells wide and one line long whichever one turns up.
    #[test]
    fn a_path_that_ends_a_cell_a_span_or_a_line_stays_in_one_cell() {
        for (what, name) in [
            ("a pipe", "a|b.rs"),
            ("a backtick", "a`b.rs"),
            ("a run of backticks", "a```b.rs"),
            ("a leading backtick", "`ab.rs"),
            ("a trailing backtick", "ab.rs`"),
            ("a newline", "a\nb.rs"),
            ("a carriage return", "a\rb.rs"),
            ("a tab", "a\tb.rs"),
            ("a backslash", "a\\b.rs"),
            ("a bell", "a\u{7}b.rs"),
            ("everything at once", "a|`\n`|b.rs"),
        ] {
            let mutants = vec![mutant(&format!("/w/src/{name}"), 1, "relational.gt_to_ge", Outcome::Survived)];
            let text = summary(&mutants, &root());
            let rows = file_rows(&text);

            assert_eq!(rows.len(), 1, "{what} must leave the file on one row: {text}");
            assert_eq!(cells(&rows[0]), 4, "{what} must leave one row of two cells: {}", rows[0]);
            assert!(rows[0].ends_with("| 1 |"), "{what} must keep the count in the row: {}", rows[0]);
        }
    }

    /// Two files whose names differ have to render as cells that differ, or the survivor count in
    /// the next column is attributed to a file that did not earn it.
    #[test]
    fn no_two_paths_render_as_the_same_cell() {
        let names = [
            "a|b.rs",
            "a\\|b.rs",
            "a\\b.rs",
            "ab.rs",
            "a\nb.rs",
            "a\\nb.rs",
            "a`b.rs",
            "a``b.rs",
            " a.rs",
            "a.rs ",
            "a.rs",
            "`a.rs`",
            "a\u{7}b.rs",
            "a\\u{0007}b.rs",
            "",
        ];

        for (index, left) in names.iter().enumerate() {
            for right in &names[index + 1..] {
                assert_ne!(cell(left), cell(right), "{left:?} and {right:?} render alike");
            }
        }
    }

    /// The delimiter has to be longer than any run of backticks inside the cell, and the content
    /// must not begin or end with one, or the span closes early and the rest of the path leaks into
    /// the table as Markdown.
    #[test]
    fn a_code_span_is_fenced_longer_than_the_backticks_it_holds() {
        assert_eq!(cell("a`b"), "``a`b``");
        assert_eq!(cell("a``b"), "```a``b```");
        assert_eq!(cell("`a`"), "`` `a` ``");

        // A code span cannot be empty, so the empty path is a pair of spaces rather than nothing:
        // "consists entirely of spaces" is the one case the code-span rule leaves alone, and a cell
        // that renders as nothing at all would read as a table this tool failed to fill in.
        assert_eq!(cell(""), "`  `");
    }
}
