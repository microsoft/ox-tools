// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;
use std::sync::{Mutex, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use ignore::{DirEntry, WalkBuilder, WalkState};

use super::Filter;
use crate::config::Config;
use crate::host::Host;
use crate::{Error, IoOperation, sanitize};

/// The files a walk found, and how many entries it had to leave out.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    /// The files to check, sorted and without duplicates.
    pub(crate) files: Vec<Utf8PathBuf>,

    /// How many entries could not be read or named, each reported on the error stream. A run that
    /// skipped any did not see the whole tree, so it cannot report the tree as clean.
    pub(crate) skipped: usize,
}

impl Collected {
    /// Why the walk was incomplete, phrased to join a command's failure message, or `None` when
    /// nothing was skipped.
    pub(crate) fn incompleteness(&self) -> Option<String> {
        match self.skipped {
            0 => None,
            1 => Some(String::from("1 entry under the selected paths could not be read")),
            skipped => Some(format!("{skipped} entries under the selected paths could not be read")),
        }
    }
}

/// Collects the files to check under `roots`.
///
/// A root that names a file is taken at its word: asking for a file by name is an explicit
/// instruction, and silently declining to check it because it did not match a glob would be
/// baffling. Only the files found by walking a directory are filtered, and they are filtered by
/// their path relative to `base`, which is the project root the configuration file's globs are
/// written against.
///
/// A directory entry that cannot be read is reported on the host's error stream and the walk
/// carries on, for the same reason an unreadable file does not end a run: a repository will
/// contain a directory this user cannot open, and losing the other nine hundred files over it
/// would make the tool unusable in exactly the setting it is meant for. The skipped entries are
/// counted so that the run can still end with a failure status. A root that cannot be opened at
/// all is different — that is the instruction itself failing — and stays an error.
///
/// # Errors
///
/// Fails if a root cannot be opened.
pub(crate) fn collect(
    host: &mut dyn Host,
    roots: &[Utf8PathBuf],
    base: &Utf8Path,
    config: &Config,
    filter: &Filter,
) -> Result<Collected, Error> {
    let mut found = Vec::new();
    let mut skipped = 0;

    for root in roots {
        let metadata = match fs::metadata(root) {
            Ok(metadata) => metadata,
            Err(source) => {
                return Err(Error::Io {
                    operation: IoOperation::Read,
                    path: root.clone(),
                    source,
                });
            }
        };

        if metadata.is_file() {
            found.push(root.clone());
            // #[gamma::skip(loop.delete_continue, tag = "equivalent", reason = "Walking a regular-file root yields at most that same root path, which the sort and dedup below collapse into the entry pushed here.")]
            continue;
        }

        skipped += walk(host, root, base, config, filter, &mut found);
    }

    // The walk visits directory entries in whatever order the file system reports them, which is
    // not stable across machines. Sorting makes a run's output — and so its diff in CI — the same
    // everywhere.
    found.sort_unstable();
    found.dedup();

    Ok(Collected { files: found, skipped })
}

/// Walks one directory in parallel, adding the files the filter admits.
///
/// Uses the `ignore` crate's parallel walker so that large trees with many directories benefit
/// from concurrent readdir.  Warnings about unreadable entries are collected and flushed to the
/// host's error stream after the walk, because the host is not thread-safe. Returns how many
/// entries were skipped.
fn walk(host: &mut dyn Host, root: &Utf8Path, base: &Utf8Path, config: &Config, filter: &Filter, found: &mut Vec<Utf8PathBuf>) -> usize {
    let mut builder = WalkBuilder::new(root);

    _ = builder
        .hidden(!config.visit_hidden)
        .parents(config.respect_gitignore)
        .git_ignore(config.respect_gitignore)
        .git_global(config.respect_gitignore)
        .git_exclude(config.respect_gitignore)
        .ignore(config.respect_gitignore)
        .require_git(false);

    let collected: Mutex<Vec<Utf8PathBuf>> = Mutex::new(Vec::new());
    let warnings: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

    builder.build_parallel().run(|| {
        let collected = &collected;
        let warnings = &warnings;

        Box::new(move |entry| {
            visit(
                entry,
                root,
                base,
                filter,
                &mut |warning, skipped| warnings.lock().unwrap_or_else(PoisonError::into_inner).push((warning, skipped)),
                &mut |path| collected.lock().unwrap_or_else(PoisonError::into_inner).push(path),
            )
        })
    });

    found.extend(collected.into_inner().unwrap_or_default());

    let mut skipped_count = 0;
    for (warning, skipped) in warnings.into_inner().unwrap_or_default() {
        skipped_count += usize::from(skipped);
        // Writing the warning is best effort: a run whose error stream has gone away has bigger
        // problems than a directory it could not open, and neither is a reason to stop looking
        // at the files it can read.
        let _ignored = writeln!(host.err(), "{warning}");
    }

    skipped_count
}

/// Takes one entry of a walk under `root`: warns about what could not be read, admits a regular
/// file the filter admits, and tells the walk whether to descend. A warning is passed with whether
/// it left the entry out of the walk.
fn visit(
    entry: Result<DirEntry, ignore::Error>,
    root: &Utf8Path,
    base: &Utf8Path,
    filter: &Filter,
    warn: &mut dyn FnMut(String, bool),
    admit: &mut dyn FnMut(Utf8PathBuf),
) -> WalkState {
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) => {
            warn(
                format!(
                    "spellotron: skipping an entry under {}: {}",
                    sanitize::present(root.as_str(), false),
                    sanitize::present(&error.to_string(), false)
                ),
                true,
            );
            return WalkState::Continue;
        }
    };

    // An ignore file with a line that does not parse still applies the lines that do, so the walk
    // goes on, but the files it selects may not be the ones the user's rules describe.
    if let Some(error) = entry.error() {
        warn(
            format!(
                "spellotron: some ignore rules under {} were not applied: {}",
                sanitize::present(&entry.path().to_string_lossy(), false),
                sanitize::present(&error.to_string(), false)
            ),
            false,
        );
    }

    // Every message the tool prints names a path as text, so a path that is not text is one it
    // cannot report on; it is skipped, with everything below it, but not silently.
    let Some(path) = Utf8Path::from_path(entry.path()) else {
        warn(
            format!(
                "spellotron: skipping {}: its name is not valid UTF-8",
                sanitize::present(&entry.path().to_string_lossy(), false)
            ),
            true,
        );
        return WalkState::Skip;
    };
    let relative = path.strip_prefix(base).unwrap_or(path);

    let Some(kind) = entry.file_type() else {
        return WalkState::Continue;
    };

    if kind.is_dir() {
        return if entry.depth() > 0 && filter.prunes(relative) {
            WalkState::Skip
        } else {
            WalkState::Continue
        };
    }

    // Directories, symlinks, sockets, and devices are all skipped: only a regular file has text
    // worth checking, and "not a directory" is not the same test.
    // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "std FileType kinds are mutually exclusive on Unix and Windows, so a FileType for which is_file holds never reports is_symlink; the second conjunct cannot change the result.")]
    // #[gamma::skip(logical.and_remove_left, logical.and_to_or, tag = "platform", reason = "On Windows std reports is_file exactly when an entry is neither a symlink nor a directory, and directories have returned above, so is_file adds nothing to !is_symlink there; on Unix a socket tells them apart and has a direct test.")]
    #[expect(clippy::filetype_is_file, reason = "only regular files are checked, not every non-directory")]
    let regular = kind.is_file() && !kind.is_symlink();
    if regular && filter.admits(relative) {
        admit(path.to_owned());
    }

    WalkState::Continue
}

#[cfg_attr(coverage_nightly, coverage(off))]
#[cfg(test)]
pub(super) fn walk_entries(
    host: &mut dyn Host,
    root: &Utf8Path,
    base: &Utf8Path,
    filter: &Filter,
    found: &mut Vec<Utf8PathBuf>,
    entries: impl IntoIterator<Item = Result<DirEntry, ignore::Error>>,
) -> usize {
    let mut skipped_count = 0;
    for entry in entries {
        let _state = visit(
            entry,
            root,
            base,
            filter,
            &mut |warning, skipped| {
                skipped_count += usize::from(skipped);
                let _ignored = writeln!(host.err(), "{warning}");
            },
            &mut |path| found.push(path),
        );
    }
    skipped_count
}

#[cfg(test)]
mod tests {
    use std::{fs, slice};

    use camino::{Utf8Path, Utf8PathBuf};
    use tempfile::TempDir;

    use super::{Collected, collect};
    use crate::config::Config;
    use crate::discover::Filter;
    use crate::host::BufferHost;

    fn tree() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("tests need a writable temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("the temporary directory path is UTF-8");
        fs::create_dir_all(root.join("src")).expect("the temporary directory is writable");
        fs::write(root.join("src").join("lib.rs"), "").expect("the temporary directory is writable");
        (guard, root)
    }

    /// What collecting `roots` against `base` found, and what it wrote to the error stream.
    fn collected(roots: &[Utf8PathBuf], base: &Utf8Path, config: &Config) -> (Collected, String) {
        let mut host = BufferHost::new();
        let filter = Filter::new(config).expect("the test globs compile");
        let collected = collect(&mut host, roots, base, config, &filter).expect("the test roots open");
        (collected, host.errors().to_owned())
    }

    /// A file name that is not valid Unicode on this platform.
    fn not_text(name: &str) -> std::ffi::OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            let mut bytes = name.as_bytes().to_vec();
            bytes.insert(3, 0xff);
            std::ffi::OsString::from_vec(bytes)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            let mut wide: Vec<u16> = name.encode_utf16().collect();
            wide.insert(3, 0xd800);
            std::ffi::OsString::from_wide(&wide)
        }
    }

    #[test]
    fn several_skipped_entries_are_counted_in_the_plural() {
        let collected = Collected {
            files: Vec::new(),
            skipped: 2,
        };

        assert_eq!(
            collected.incompleteness().as_deref(),
            Some("2 entries under the selected paths could not be read")
        );
    }

    #[test]
    fn only_entries_left_out_of_the_walk_count_as_skipped() {
        let (_guard, root) = tree();
        fs::write(root.as_std_path().join(not_text("notvalid.rs")), "").expect("the temporary directory is writable");
        fs::write(root.join("src").join(".gitignore"), "[z-a]\n").expect("the temporary directory is writable");

        let (collected, errors) = collected(slice::from_ref(&root), &root, &Config::default());

        assert_eq!(collected.skipped, 1, "{errors}");
        assert!(errors.contains("its name is not valid UTF-8"), "{errors}");
        assert!(errors.contains("some ignore rules under"), "{errors}");
    }

    #[test]
    fn a_directory_named_as_a_root_is_read_even_when_excluded_as_a_whole() {
        // A directory the walk reads has its ignore files parsed, so a broken one below the root
        // shows whether the walk went into the root.
        let (_guard, root) = tree();
        fs::create_dir_all(root.join("src").join("deep")).expect("the temporary directory is writable");
        fs::write(root.join("src").join("deep").join(".gitignore"), "[z-a]\n").expect("the temporary directory is writable");
        let config = Config {
            exclude: vec![String::from("src/**")],
            ..Config::default()
        };

        let (_collected, errors) = collected(&[root.join("src")], &root, &config);

        assert!(errors.contains("deep"), "the named root was not read: {errors}");
    }

    #[test]
    fn a_symbolic_link_to_a_checked_file_is_not_collected() {
        let (_guard, root) = tree();
        crate::test_links::symlink_file(root.join("src").join("lib.rs"), root.join("link.rs"));

        let (collected, _errors) = collected(slice::from_ref(&root), &root, &Config::default());

        assert_eq!(collected.files, [root.join("src").join("lib.rs")]);
    }

    #[test]
    #[cfg(unix)]
    fn a_socket_named_like_a_checked_file_is_not_collected() {
        let (_guard, root) = tree();
        let _listener = std::os::unix::net::UnixListener::bind(root.join("socket.rs")).expect("the temporary directory takes a socket");

        let (collected, _errors) = collected(slice::from_ref(&root), &root, &Config::default());

        assert_eq!(collected.files, [root.join("src").join("lib.rs")]);
    }
}
