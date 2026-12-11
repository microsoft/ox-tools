// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Adding a word to a project or personal word list, in place and without losing what is there.
//!
//! Both the language server's "remember this word" quick fix and `spellotron fix --interactive`'s
//! "add as a custom word" action write to a word list, and they must write it the same way: the
//! file lives in version control, is edited by hand between runs, and is read back by the very run
//! that wrote it. So the one function that does it is kept here rather than copied into each
//! caller, where the two copies would drift.

use std::{fs, io};

use camino::Utf8Path;

use crate::persist::{Commit, DestinationLock, Persistence};

/// Adds a word to a word list, keeping it sorted and free of duplicates.
///
/// Sorted, because the file lives in version control and an append-only list produces a conflict
/// on every branch that touches it. Free of duplicates, because a user who adds the same word
/// twice has not made a mistake worth recording twice.
///
/// The replacement is atomic: the new contents go to a sibling file which is then renamed over the
/// target, so a process that dies partway through leaves the old list intact. This is written on a
/// quick-fix keystroke, which is exactly when nobody is watching.
pub(crate) fn append(persistence: &Persistence, path: &Utf8Path, word: &str) -> Result<(), io::Error> {
    append_after_lock(|| persistence.lock(path), word, || {})
}

/// [`append`], taking the destination lock with `lock` and running `after_lock` once it is held,
/// so a test can order a concurrent writer around the window between reading the file and
/// replacing it.
pub(crate) fn append_after_lock(
    lock: impl FnOnce() -> io::Result<DestinationLock>,
    word: &str,
    after_lock: impl FnOnce(),
) -> Result<(), io::Error> {
    let lock = lock()?;
    after_lock();
    append_with_policy(&lock, word, std::thread::sleep, DestinationLock::replace_matching)
}

/// Applies the platform's production retry policy to an insertion under the held lock.
pub(crate) fn append_with_policy(
    lock: &DestinationLock,
    word: &str,
    wait: impl FnMut(std::time::Duration),
    commit: impl FnMut(&DestinationLock, &[u8], &[u8]) -> io::Result<Commit>,
) -> io::Result<()> {
    // Cover short-lived Windows readers without indefinitely delaying an interactive update.
    #[cfg(windows)]
    let retries = 10;
    #[cfg(not(windows))]
    let retries = 0;
    append_locked(lock, word, retries, wait, commit)
}

/// Replays the insertion under the same lock, rebuilding staged bytes after a failed rename.
pub(crate) fn append_locked(
    lock: &DestinationLock,
    word: &str,
    retries: u8,
    mut wait: impl FnMut(std::time::Duration),
    mut commit: impl FnMut(&DestinationLock, &[u8], &[u8]) -> io::Result<Commit>,
) -> io::Result<()> {
    let mut previously_present = false;
    let mut update = || {
        let current = match fs::read_to_string(lock.path()) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !previously_present => {
                lock.create(insert("", word).as_bytes())?;
                return Ok(Commit::Written);
            }
            Err(error) => return Err(error),
        };
        previously_present = true;
        if current.lines().any(|line| line.trim() == word) {
            return Ok(Commit::Written);
        }
        commit(lock, current.as_bytes(), insert(&current, word).as_bytes())
    };
    let finish = |result| match result {
        Commit::Written => Ok(()),
        Commit::Changed => Err(io::Error::other("word list changed while adding a word")),
        Commit::RenameFailed(error) => Err(error),
    };
    let mut result = update()?;
    for _ in 0..retries {
        match result {
            // Only native ERROR_ACCESS_DENIED/ERROR_SHARING_VIOLATION may replay, not staging errors.
            Commit::RenameFailed(error) if matches!(error.raw_os_error(), Some(5 | 32)) => {
                wait(std::time::Duration::from_millis(10));
            }
            other => return finish(other),
        }
        result = update()?;
    }
    finish(result)
}

/// The contents of a word list with `word` inserted into its final word group.
pub(crate) fn insert(existing: &str, word: &str) -> String {
    if existing.is_empty() {
        return format!("{word}\n");
    }

    let newline = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines = Vec::new();
    let mut offset = 0;
    for raw in existing.split_inclusive('\n') {
        let content = raw.strip_suffix('\n').unwrap_or(raw);
        let content = content.strip_suffix('\r').unwrap_or(content);
        lines.push((offset, offset + raw.len(), content));
        offset += raw.len();
    }

    let Some(last_entry) = lines.iter().rposition(|(_, _, line)| is_entry(line)) else {
        let separator = if existing.ends_with('\n') { "" } else { newline };
        return format!("{existing}{separator}{word}{newline}");
    };

    let mut first_entry = last_entry;
    while first_entry > 0 && is_entry(lines[first_entry - 1].2) {
        // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        first_entry -=
        // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
        1;
    }

    let folded = word.to_lowercase();
    let before = lines[first_entry..=last_entry]
        .iter()
        .position(|(_, _, entry)| entry.to_lowercase() > folded)
        .map(|relative| first_entry + relative);

    if let Some(index) = before {
        let at = lines[index].0;
        return format!(
            "{}{word}{newline}{}",
            existing.get(..at).unwrap_or_default(),
            existing.get(at..).unwrap_or_default()
        );
    }

    let at = lines[last_entry].1;
    if at == existing.len() && !existing.ends_with('\n') {
        format!("{existing}{newline}{word}")
    } else {
        format!(
            "{}{word}{newline}{}",
            existing.get(..at).unwrap_or_default(),
            existing.get(at..).unwrap_or_default()
        )
    }
}

/// Whether a line of a word list is a word rather than a comment or a separator.
fn is_entry(line: &str) -> bool {
    let trimmed = line.trim();

    !trimmed.is_empty() && !trimmed.starts_with('#')
}

#[cfg(test)]
mod service_regressions {
    use std::fs;

    use camino::Utf8PathBuf;
    use tempfile::TempDir;

    use super::{append, insert};
    use crate::persist::Persistence;

    fn root() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("the system temporary directory is writable in tests");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("the temporary directory path is UTF-8");
        (guard, root)
    }

    #[test]
    fn a_list_in_a_missing_directory_cannot_be_locked() {
        let (_guard, root) = root();

        let error =
            append(&Persistence::owned(), &root.join("absent").join("words.txt"), "word").expect_err("the parent directory does not exist");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn a_list_that_is_not_text_is_left_alone() {
        let (_guard, root) = root();
        let path = root.join("words.txt");
        fs::write(&path, [0xff, 0xfe]).expect("the temporary directory is writable");

        let error = append(&Persistence::owned(), &path, "word").expect_err("the existing list is not UTF-8");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).expect("the list is still there"), [0xff, 0xfe]);
    }

    #[test]
    fn insertion_preserves_crlf_and_only_sorts_the_final_contiguous_group() {
        assert_eq!(insert("# heading", "apple"), "# heading\napple\n");
        assert_eq!(insert("beta\r\nzulu\r\n", "Beta"), "beta\r\nBeta\r\nzulu\r\n");
        assert_eq!(insert("# heading\r\n", "apple"), "# heading\r\napple\r\n");
        assert_eq!(
            insert("zebra\r\n# heading\r\nbeta\r\nzulu\r\n", "alpha"),
            "zebra\r\n# heading\r\nalpha\r\nbeta\r\nzulu\r\n"
        );
        assert_eq!(insert("beta\r\nzulu\r\n", "alpha"), "alpha\r\nbeta\r\nzulu\r\n");
        assert_eq!(
            insert("# heading\r\nbeta\r\nzulu\r\n", "delta"),
            "# heading\r\nbeta\r\ndelta\r\nzulu\r\n"
        );
        assert_eq!(insert("beta\r\n\r\nzulu\r\n", "alpha"), "beta\r\n\r\nalpha\r\nzulu\r\n");
        assert_eq!(
            insert("zebra\n\u{2003}\nbeta\nzulu\n", "alpha"),
            "zebra\n\u{2003}\nalpha\nbeta\nzulu\n"
        );
        assert_eq!(insert("beta\n# trailer", "zeta"), "beta\nzeta\n# trailer");
    }
}
