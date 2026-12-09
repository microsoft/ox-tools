// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Copying a source tree into the scratch directory.
//!
//! Nothing here checks for interruption. The copy precedes the run's first contained spawn, so no
//! signal handler is armed yet and Ctrl-C takes effect immediately by the default disposition. The
//! scratch tree is left behind for the next run to clear, and the operating system releases its
//! lock when the process dies.

use core::sync::atomic::{AtomicBool, Ordering};
use std::fs::{self, File, FileTimes};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};
use ignore::{WalkBuilder, WalkState};

use crate::Result;
use crate::error::{Error, error};

/// Version control directories, which are large, hold nothing a build reads, and are actively
/// hazardous in a tree a tool is rewriting: a stray command run from the scratch copy could commit
/// instrumented source over the user's work.
pub(super) const VCS_DIRS: [&str; 7] = [".git", ".hg", ".bzr", ".svn", "_darcs", ".jj", ".pijul"];

/// The VCS metadata visible from a source or scratch location.
///
/// The copy deliberately omits every [`VCS_DIRS`] entry, so an external scratch location is only
/// semantically equivalent when it can still find the same metadata through one of its ancestors.
pub(super) fn visible_vcs_metadata(path: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut found = Vec::new();
    let directory = crate::paths::physical(path).unwrap_or_else(|_unresolved| path.to_path_buf());

    for directory in directory.ancestors() {
        for name in VCS_DIRS {
            let marker = directory.join(name);

            if fs::symlink_metadata(marker.as_std_path()).is_ok() {
                found.push(crate::paths::physical(&marker).unwrap_or(marker));
            }
        }
    }

    found.sort();
    // #[gamma::skip(all, reason = "Distinct ancestor VCS markers can resolve to one physical path through native links; reproducing those aliases depends on platform link privileges and path resolution.", tag = "native-boundary")]
    found.dedup();
    found
}

/// Whether copy-on-write cloning is still worth attempting during one synchronization operation.
///
/// A filesystem either supports reflinks or does not, so one failure settles it for every later
/// file in that operation and its fresh-copy fallback. The check is a latch rather than a per-file
/// probe because the failure is not always reported as [`std::io::ErrorKind::Unsupported`] — some
/// platforms return a plain permission or argument error — so there is nothing reliable to match
/// on. A later operation starts with a fresh latch because the path may have been rebound to a
/// different filesystem and no cross-operation state is needed for correctness.
#[derive(Clone, Debug)]
pub struct Reflinks {
    works: Arc<AtomicBool>,
}

impl Default for Reflinks {
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn default() -> Self {
        Self::new()
    }
}

impl Reflinks {
    /// Starts an independent operation that has not observed a clone failure.
    #[must_use]
    pub fn new() -> Self {
        Self {
            works: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Whether a clone is worth attempting for the next file.
    #[must_use]
    pub fn worth_trying(&self) -> bool {
        // #[gamma::skip(logical.and_remove_left, reason = "Target-specific equivalence for the archived Windows/MSVC campaign: reflink_supported is !cfg!(target_env=musl), hence true on this target. true && self.works.load is identical to self.works.load including its single atomic read. This is not asserted equivalent on musl, where the guard remains important.", tag = "equivalent")]
        reflink_supported() && self.works.load(Ordering::Relaxed)
    }

    /// Records that this destination cannot clone, so the rest of the copy stops asking.
    pub fn unsupported(&self) {
        self.works.store(false, Ordering::Relaxed);
    }
}

/// How much of a tree a copy takes.
#[derive(Debug, Clone, Copy, Default)]
pub struct CopyOptions {
    /// Whether files version control ignores are copied along with the rest.
    ///
    /// The escape hatch for a tree whose `.gitignore` excludes something the build genuinely reads
    /// — a generated module, a fixture — where editing a shared ignore file to suit one tool is
    /// not an option.
    pub copy_ignored: bool,
}

/// Copies a source tree, skipping build output, version control and the scratch directory itself.
///
/// `skip` is the directory the copy is being written under when that sits inside the source tree,
/// which is the default arrangement; without it the copy would try to copy itself.
///
/// Test-only. What these tests check is what ends up in the destination, which is the same either
/// way a file gets there.
#[cfg(test)]
pub(super) fn copy_tree(from: &Utf8Path, to: &Utf8Path, skip: &Utf8Path) -> Result<()> {
    copy_tree_with(from, to, skip, CopyOptions::default(), &Reflinks::new())
}

/// Copies a source tree, taking what a run asked for into account.
///
/// Untracked files that version control ignores are not copied unless [`CopyOptions::copy_ignored`]
/// says otherwise. A tree's own `.gitignore` describes exactly the files that are regenerable or
/// machine-local, and skipping them is usually the difference between copying a source tree and
/// copying a source tree plus everything ever built in it.
///
/// Tracked files are copied whatever the ignore rules say. Git itself treats an ignore rule as
/// advice about what to add, not about what to keep, so a tracked file matching one is still part
/// of the tree — and mutant discovery, which walks the tree rather than asking git, finds and
/// mutates it. Leaving it out of the copy would fail the build over a file the real tree has.
///
/// `reflinks` is shared with every copy path in the current synchronization operation.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn copy_tree_with(from: &Utf8Path, to: &Utf8Path, skip: &Utf8Path, options: CopyOptions, reflinks: &Reflinks) -> Result<()> {
    fs::create_dir_all(to.as_std_path()).map_err(|cause| error!("could not create the scratch tree at `{to}`").caused_by(cause))?;

    let failure: Mutex<Option<Error>> = Mutex::new(None);

    let mut builder = WalkBuilder::new(from.as_std_path());

    let _builder = builder
        // A build reads `.cargo/config.toml`, `.rustfmt.toml` and friends, none of which are
        // hidden in any sense that matters here.
        .hidden(false)
        // Only ignore files inside the tree have any say. Reading them from parent directories
        // means a checkout nested under a directory whose `.gitignore` says `*` copies as nothing
        // at all, and the resulting empty tree fails the build for reasons nobody can see.
        .parents(false)
        // `.gitignore` describes what git would restore, which is only meaningful in something git
        // is actually tracking. Outside a repository the same file is a leftover.
        .require_git(true)
        .git_ignore(!options.copy_ignored)
        .git_exclude(!options.copy_ignored)
        // A user's global ignore file describes their machine, not this project, and a rule in it
        // would silently change what a shared tree copies to.
        // #[gamma::skip(all, reason = "The ignore crate discovers the global Git ignore file through process-wide home/configuration state; tests must not replace the shared host's Git configuration.", tag = "native-boundary")]
        .git_global(false)
        // `.ignore` is a search convention. It routinely excludes vendored or generated code that
        // a build genuinely needs.
        .ignore(false)
        // A link is recreated rather than followed, so there is nothing to descend into and no
        // cycle to guard against.
        .follow_links(false);

    let root = from.to_owned();
    let destination = to.to_owned();
    let excluded = skip.to_owned();

    builder.build_parallel().run(|| {
        let root = root.clone();
        let destination = destination.clone();
        let excluded = excluded.clone();
        let failure = &failure;
        let reflinks = reflinks.clone();

        Box::new(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,

                // An unreadable directory or a broken entry is reported rather than skipped. A
                // file missing from the copy produces a build failure naming something unrelated,
                // which is far harder to act on than the permission error that caused it.
                Err(cause) => {
                    record(failure, error!("could not read the source tree").caused_by(cause));

                    return WalkState::Quit;
                }
            };

            let Some(source) = Utf8Path::from_path(entry.path()) else {
                record(
                    failure,
                    error!("`{}` is not valid UTF-8 and cannot be copied", entry.path().display()),
                );

                return WalkState::Quit;
            };

            // The walker yields the root itself first, which is the destination, not something to
            // put inside it.
            let Ok(relative) = source.strip_prefix(&root) else {
                return WalkState::Continue;
            };

            // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "The root entry would only recreate the destination directory that already exists.")]
            if relative.as_str().is_empty() {
                return WalkState::Continue;
            }

            // #[gamma::skip(call.replace_with_default, tag = "timeout", reason = "written by cargo gamma suppress 2026-12-03")]
            if is_pruned(source, relative, &excluded) {
                return WalkState::Skip;
            }

            match copy_entry(source, &destination.join(relative), &reflinks) {
                Ok(()) => WalkState::Continue,
                Err(cause) => {
                    record(failure, cause);

                    WalkState::Quit
                }
            }
        })
    });

    match failure.into_inner() {
        Ok(Some(cause)) => return Err(cause),
        Ok(None) => {}

        // The lock is only ever held while recording a failure, so it can only be poisoned by a
        // panic in this crate, and the panic itself is the thing worth reporting.
        Err(poisoned) => {
            if let Some(cause) = poisoned.into_inner() {
                return
                // #[gamma::skip(result.err_to_ok, reason = "This branch requires the internally constructed failure Mutex to be poisoned with Some(Error). Its sole writer record holds the guard only across held.is_none and assignment to a guaranteed None. Those operations cannot unwind: no allocation, user callback, error formatting or dropping a previous Some occurs under the lock. Skipped causes drop only after the guard; ordinary walker errors use record without panicking. A walker callback panic cannot poison this mutex through this nonpanicking critical section. Thus into_inner cannot return PoisonError on any safe normal copy input, and this tail Err replacement is unreachable.", tag = "equivalent")]
                Err(cause);
            }
        }
    }

    copy_tracked(from, to, skip, reflinks)
}

/// Copies the files git tracks that the walk left behind.
///
/// Only files an ignore rule hid are still missing at this point, which is a handful in the trees
/// where it happens and none at all in the rest, so each candidate is settled by a single stat
/// rather than by re-deriving what the walk decided.
#[cfg_attr(coverage_nightly, coverage(off))]
fn copy_tracked(from: &Utf8Path, to: &Utf8Path, skip: &Utf8Path, reflinks: &Reflinks) -> Result<()> {
    copy_tracked_with(from, to, skip, reflinks, tracked_files)
}

fn copy_tracked_with(
    from: &Utf8Path,
    to: &Utf8Path,
    skip: &Utf8Path,
    reflinks: &Reflinks,
    list: impl FnOnce(&Utf8Path) -> Result<Option<Vec<Utf8PathBuf>>>,
) -> Result<()> {
    let Some(tracked) = list(from)? else {
        return Ok(());
    };

    for relative in tracked {
        if is_pruned_anywhere(from, &relative, skip) {
            continue;
        }

        let source = from.join(&relative);
        let destination = to.join(&relative);

        if fs::symlink_metadata(destination.as_std_path()).is_ok() {
            continue;
        }

        // A file that is in the index but not on disk — staged for deletion, or a submodule's
        // directory standing in for a checkout that was never made — is not something the real
        // tree builds against either.
        if fs::symlink_metadata(source.as_std_path()).is_err() {
            continue;
        }

        copy_entry(&source, &destination, reflinks)?;
    }

    Ok(())
}

/// Every path git tracks under `root`, or `None` when there is no repository to ask.
///
/// Asking git rather than reading the index directly keeps this working for a worktree, a
/// submodule and a repository whose index format is newer than any library would understand. A
/// directory that is not a repository, or a machine with no git at all, gets `None` and the
/// ignore walk's answer stands on its own.
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn tracked_files(root: &Utf8Path) -> Result<Option<Vec<Utf8PathBuf>>> {
    #[cfg(any(test, feature = "internals"))]
    if let Some(output) =
        super::sync::native_test_util::SCRIPTED_TRACKED.with_borrow_mut(|reader| reader.as_mut().map(|reader| reader(root)))
    {
        return output;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root.as_std_path())
        .args(["ls-files", "-z"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok();

    let Some(output) = output else {
        return Ok(None);
    };

    if !output.status.success() {
        return Ok(None);
    }

    parse_tracked_files(root, &output.stdout).map(Some)
}

fn parse_tracked_files(root: &Utf8Path, stdout: &[u8]) -> Result<Vec<Utf8PathBuf>> {
    let mut tracked = Vec::new();

    for name in stdout.split(|byte| *byte == 0).filter(|name| !name.is_empty()) {
        let name = str::from_utf8(name)
            .map_err(|cause| error!("git reported a tracked path that is not valid UTF-8 in `{root}`").caused_by(cause))?;

        tracked.push(Utf8PathBuf::from(name));
    }

    Ok(tracked)
}

/// Returns whether any directory on the way to `relative` is one the copy leaves out.
///
/// The walk prunes a directory and never looks inside it; a path named by git arrives whole, so
/// each of its ancestors has to be put to the same question.
fn is_pruned_anywhere(root: &Utf8Path, relative: &Utf8Path, excluded: &Utf8Path) -> bool {
    let mut prefix = Utf8PathBuf::new();

    for component in relative.components() {
        prefix.push(component);

        if is_pruned(&root.join(&prefix), &prefix, excluded) {
            return true;
        }
    }

    false
}

/// Records the first failure, which is the one reported.
///
/// Later failures are usually consequences of the first — a walk that hit an unreadable directory
/// tends to hit its siblings too — and the walk is stopping regardless.
fn record(failure: &Mutex<Option<Error>>, cause: Error) {
    if let Ok(mut held) = failure.lock()
        && held.is_none()
    {
        *held = Some(cause);
    }
}

/// Returns whether an entry and everything under it should be left out of the copy.
pub(super) fn is_pruned(source: &Utf8Path, relative: &Utf8Path, excluded: &Utf8Path) -> bool {
    // #[gamma::skip(all, reason = "failing to prune the copy destination recursively copies that destination into itself until the mutation run times out")]
    if source == excluded {
        return true;
    }

    let Some(name) = relative.file_name() else {
        return false;
    };

    if VCS_DIRS.contains(&name) {
        return true;
    }

    // Build output is expensive to copy and regenerated anyway. At the top of the tree the name
    // settles it; deeper down it does not, since `src/target/` is an ordinary module directory, so
    // a nested one has to prove itself by carrying the tag cargo writes into every target
    // directory it owns.
    name == "target" && (relative.parent() == Some(Utf8Path::new("")) || source.join("CACHEDIR.TAG").as_std_path().exists())
}

/// Copies one entry, preserving what it is.
#[cfg_attr(coverage_nightly, coverage(off))]
fn copy_entry(source: &Utf8Path, destination: &Utf8Path, reflinks: &Reflinks) -> Result<()> {
    let metadata = fs::symlink_metadata(source.as_std_path()).map_err(|cause| error!("could not read `{source}`").caused_by(cause))?;

    if metadata.is_dir() {
        return fs::create_dir_all(destination.as_std_path()).map_err(|cause| error!("could not create `{destination}`").caused_by(cause));
    }

    // The parallel walk visits each directory as its own entry and creates it there, so by the time
    // a file is reached its parent almost always exists — placing it straight away keeps the
    // per-file `create_dir_all` (a `mkdir` returning `EEXIST` and an `is_dir` `stat`) off the common
    // path. The walk has no ordering between a file and its directory, though, so one case is left:
    // a file reached first. Only then is the parent created and the copy retried once, which keeps
    // the parallel-walk safety the unconditional call had — `create_dir_all` is idempotent, so a
    // parent another thread finished in the meantime is not a conflict, and a parent that is a plain
    // file surfaces here as the same "could not create" the unconditional call raised.
    // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "Creating the parent before the sole placement preserves the copy but repeats directory work on the common path.")]
    if place(&metadata, source, destination, reflinks).is_err() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent.as_std_path()).map_err(|cause| error!("could not create `{parent}`").caused_by(cause))?;
        }

        return place(&metadata, source, destination, reflinks);
    }

    Ok(())
}

/// Copies one non-directory entry — a symlink verbatim, anything else as a file — assuming its
/// parent already exists.
#[cfg_attr(coverage_nightly, coverage(off))]
fn place(metadata: &fs::Metadata, source: &Utf8Path, destination: &Utf8Path, reflinks: &Reflinks) -> Result<()> {
    if metadata.is_symlink() {
        copy_symlink(source, destination)
    } else {
        copy_file(source, destination, reflinks)
    }
}

/// Recreates a symlink rather than copying what it points at.
///
/// Following the link instead would materialize its target inside the scratch tree, which for a
/// link pointing outside the workspace — a home directory, a data mount — means copying that
/// wholesale. The link is reproduced verbatim, including a relative or broken one, since a build
/// that worked with it in the original tree is the thing being reproduced.
fn copy_symlink(source: &Utf8Path, destination: &Utf8Path) -> Result<()> {
    copy_symlink_with(source, destination, create_symlink)
}

#[cfg(unix)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn create_symlink(target: &Path, destination: &Path, _: bool) -> io::Result<()> {
    std::os::unix::fs::symlink(target, destination)
}

#[cfg(windows)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(super) fn create_symlink(target: &Path, destination: &Path, directory: bool) -> io::Result<()> {
    create_windows_symlink(
        target,
        destination,
        directory,
        |target, destination| std::os::windows::fs::symlink_dir(target, destination),
        |target, destination| std::os::windows::fs::symlink_file(target, destination),
    )
}

#[cfg(windows)]
fn create_windows_symlink(
    target: &Path,
    destination: &Path,
    directory: bool,
    create_directory: impl FnOnce(&Path, &Path) -> io::Result<()>,
    create_file: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if directory {
        create_directory(target, destination)
    } else {
        create_file(target, destination)
    }
}

fn copy_symlink_with(
    source: &Utf8Path,
    destination: &Utf8Path,
    create: impl FnOnce(&std::path::Path, &std::path::Path, bool) -> std::io::Result<()>,
) -> Result<()> {
    let target = fs::read_link(source.as_std_path()).map_err(|cause| error!("could not read the link `{source}`").caused_by(cause))?;

    #[cfg(windows)]
    let directory = source
        .parent()
        .map_or_else(|| target.is_dir(), |parent| parent.as_std_path().join(&target).is_dir());
    #[cfg(not(windows))]
    let directory = false;

    create(&target, destination.as_std_path(), directory)
        .map_err(|cause| error!("could not recreate the link `{destination}`").caused_by(cause))
}

/// Copies one file, cloning it if the filesystem can.
#[cfg_attr(coverage_nightly, coverage(off))]
fn copy_file(source: &Utf8Path, destination: &Utf8Path, reflinks: &Reflinks) -> Result<()> {
    // #[gamma::skip(all, reason = "Whether this dispatch reaches a successful clone depends on the backing filesystem's native reflink support; Reflinks state transitions are tested independently.", tag = "native-boundary")]
    if reflinks.worth_trying() {
        match reflink_copy::reflink(source.as_std_path(), destination.as_std_path()) {
            Ok(()) => {
                freshen(destination);

                return Ok(());
            }
            // A missing parent is the parallel walk reaching a file before its directory, not a
            // filesystem that cannot clone. Surface it so `copy_entry` creates the parent and
            // retries, and leave the latch alone: one such race must not force the rest of the copy
            // onto the byte-for-byte path.
            // #[gamma::skip(all, reason = "This classifies a native clone syscall's missing-parent failure; filesystems without reflink support can reject the operation before checking the destination parent.", tag = "native-boundary")]
            Err(cause) if cause.kind() == ErrorKind::NotFound => {
                return Err(error!("could not copy `{source}` to `{destination}`").caused_by(cause));
            }
            Err(_unsupported) => {
                // #[gamma::skip(all, reason = "This call latches a failure reported by the native clone syscall; forcing that failure without changing the backing filesystem needs a separate syscall adapter.", tag = "native-boundary")]
                reflinks.unsupported();

                // A failed clone can leave a partial destination behind; remove it so the fallback
                // starts from the caller's precondition that no destination entry exists.
                let _removed = fs::remove_file(destination.as_std_path());
            }
        }
    }

    let _bytes = fs::copy(source.as_std_path(), destination.as_std_path())
        .map_err(|cause| error!("could not copy `{source}` to `{destination}`").caused_by(cause))?;

    Ok(())
}

/// Whether cloning is worth trying on this platform at all.
///
/// On musl the copy syscall the crate reaches for is not the standard one, and asking for a clone
/// there fails in ways that are not worth distinguishing from a filesystem that cannot do it.
const fn reflink_supported() -> bool {
    !cfg!(target_env = "musl")
}

/// Stamps a cloned file with the current time.
///
/// A clone preserves the source's modification time on some platforms, which leaves a fresh copy
/// looking arbitrarily old. On macOS that is not merely cosmetic: the system prunes files under
/// `/var/folders` once they pass three days, so a scratch tree cloned from an old checkout can
/// have files deleted out from under a run that is still using them.
fn freshen(destination: &Utf8Path) {
    freshen_at(destination, SystemTime::now());
}

/// Replaces the timestamp update on this thread, observing wrapper inputs without filesystem writes.
#[cfg(test)]
type FresheningObserver = Box<dyn FnMut(&Utf8Path, SystemTime)>;

#[cfg(test)]
thread_local! {
    static FRESHENING_OBSERVER: std::cell::RefCell<Option<FresheningObserver>> = const { std::cell::RefCell::new(None) };
}

fn freshen_at(destination: &Utf8Path, now: SystemTime) {
    #[cfg(test)]
    if FRESHENING_OBSERVER.with_borrow_mut(|slot| {
        slot.as_mut().is_some_and(|observer| {
            observer(destination, now);
            true
        })
    }) {
        return;
    }
    if let Ok(file) = File::options().write(true).open(destination.as_std_path()) {
        let _stamped = file.set_times(FileTimes::new().set_modified(now));
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod final_survivor_tests {
    #[test]
    #[cfg(windows)]
    fn recovered_windows_link_creation_routes_each_kind_to_its_exact_native_operation_without_creating_a_link() {
        let target = Path::new("..\\relative-link-target");
        let destination = Path::new("never-created-link");
        for directory in [false, true] {
            let calls = core::cell::Cell::new(0);
            let failure = create_windows_symlink(
                target,
                destination,
                directory,
                |actual_target, actual_destination| {
                    assert_eq!((actual_target, actual_destination), (target, destination));
                    calls.set(calls.get() + 1);
                    Err(io::ErrorKind::PermissionDenied.into())
                },
                |actual_target, actual_destination| {
                    assert_eq!((actual_target, actual_destination), (target, destination));
                    calls.set(calls.get() + 1);
                    Err(io::ErrorKind::NotFound.into())
                },
            )
            .unwrap_err();
            assert_eq!(
                failure.kind(),
                if directory {
                    io::ErrorKind::PermissionDenied
                } else {
                    io::ErrorKind::NotFound
                }
            );
            assert_eq!(calls.get(), 1);
        }
    }

    #[test]
    fn recovered_native_freshening_forwards_exactly_one_destination_to_the_timestamp_boundary_without_opening_it() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FRESHENING_OBSERVER.with_borrow_mut(|slot| *slot = None);
            }
        }
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        FRESHENING_OBSERVER.with_borrow_mut(|slot| {
            assert!(slot.is_none());
            *slot = Some(Box::new({
                let calls = std::rc::Rc::clone(&calls);
                move |path, _now| calls.borrow_mut().push(path.to_owned())
            }));
        });
        let _reset = Reset;
        let path = Utf8Path::new("never-opened-freshening-destination");
        freshen(path);
        assert_eq!(*calls.borrow(), [path.to_owned()]);
    }

    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt as _;

    use super::*;

    #[test]
    fn tracked_recovery_skips_each_rejected_prefix_without_hiding_the_later_missing_destination() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir_all(source.join("excluded")).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(source.join("excluded/pruned"), "excluded bytes").unwrap();
        fs::write(source.join("already"), "source must not overwrite destination").unwrap();
        fs::write(destination.join("already"), "preserved copied bytes").unwrap();
        fs::write(source.join("later"), "later recovered bytes").unwrap();
        let paths = ["excluded/pruned", "already", "missing-source", "later"]
            .map(Utf8PathBuf::from)
            .to_vec();
        copy_tracked_with(&source, &destination, &source.join("excluded"), &Reflinks::new(), |root| {
            assert_eq!(root, source);
            Ok(Some(paths))
        })
        .unwrap();
        assert!(!destination.join("excluded").exists());
        assert!(!destination.join("missing-source").exists());
        assert_eq!(fs::read_to_string(destination.join("already")).unwrap(), "preserved copied bytes");
        assert_eq!(fs::read_to_string(destination.join("later")).unwrap(), "later recovered bytes");
    }

    #[test]
    fn tracked_recovery_propagates_listing_errors_before_accessing_either_tree() {
        let source = Utf8Path::new("synthetic-source");
        let failure = copy_tracked_with(
            source,
            Utf8Path::new("synthetic-destination"),
            &source.join("excluded"),
            &Reflinks::new(),
            |_| Err(error!("tracked listing refused")),
        )
        .expect_err("a refused inventory must propagate before copying");
        assert_eq!(failure.message(), "tracked listing refused");
    }

    #[test]
    fn tracked_recovery_preserves_a_native_destination_collision() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir_all(source.join("blocked")).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(source.join("blocked/child"), "input bytes").unwrap();
        fs::write(destination.join("blocked"), "preserved parent collision").unwrap();
        let failure = copy_tracked_with(&source, &destination, &source.join("excluded"), &Reflinks::new(), |_| {
            Ok(Some(vec!["blocked/child".into()]))
        })
        .expect_err("neither a failed tracked inventory nor a refused native copy may report success");
        assert_eq!(failure.message(), format!("could not create `{}`", destination.join("blocked")));
        assert_eq!(
            fs::read_to_string(destination.join("blocked")).unwrap(),
            "preserved parent collision"
        );
    }

    #[test]
    fn tracked_protocol_rejects_invalid_utf8_after_a_valid_nul_delimited_prefix() {
        let root = Utf8Path::new("selected-source");
        assert_eq!(
            parse_tracked_files(root, b"\0one.rs\0two.rs\0").unwrap(),
            [Utf8PathBuf::from("one.rs"), Utf8PathBuf::from("two.rs")]
        );
        let failure = parse_tracked_files(root, b"one.rs\0\xff\0two.rs\0")
            .expect_err("a valid prefix does not authorize a partial tracked inventory");
        assert_eq!(
            failure.message(),
            "git reported a tracked path that is not valid UTF-8 in `selected-source`"
        );
    }

    #[test]
    fn a_native_unrepresentable_source_name_fails_the_actual_parallel_copy_without_discarding_prior_destination_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let source = root.join("source");
        let destination = root.join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("preserved"), "prior destination bytes").unwrap();
        #[cfg(windows)]
        let name = { std::ffi::OsString::from_wide(&[0xd800]) };
        #[cfg(unix)]
        let name = { std::ffi::OsString::from_vec(vec![0xff]) };
        let path = source.as_std_path().join(name);
        fs::write(&path, "unrepresentable input").unwrap();
        let failure = copy_tree(&source, &destination, &source.join("excluded"))
            .expect_err("the real walk must retain its invalid-path failure rather than returning a partial success");
        assert_eq!(
            failure.message(),
            format!("`{}` is not valid UTF-8 and cannot be copied", path.display())
        );
        assert_eq!(
            fs::read_to_string(destination.join("preserved")).unwrap(),
            "prior destination bytes"
        );
        fs::remove_file(&path).unwrap();
        directory.close().unwrap();
    }

    #[test]
    fn a_nonlink_source_cannot_be_recreated_as_a_link_or_silently_accepted() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let source = root.join("ordinary-file");
        let destination = root.join("not-created");
        fs::write(&source, "ordinary file bytes").unwrap();
        let failure = copy_symlink(&source, &destination).expect_err("native read_link must reject a regular source before recreation");
        assert_eq!(failure.message(), format!("could not read the link `{source}`"));
        assert!(!destination.exists());
        assert_eq!(fs::read_to_string(&source).unwrap(), "ordinary file bytes");
    }

    #[test]
    #[cfg(windows)]
    fn native_link_copy_routes_directory_and_file_targets_to_the_matching_factory_operation() {
        for directory_target in [false, true] {
            let directory = tempfile::tempdir_in(".").unwrap();
            let root = Utf8Path::from_path(directory.path()).unwrap();
            let target = root.join("target");
            let source = root.join("source-link");
            let destination = root.join("destination-link");
            fs::create_dir(&target).unwrap();
            super::super::sync::junction_for_test(&source, &target);
            if !directory_target {
                fs::remove_dir(&target).unwrap();
                fs::write(&target, "file target bytes").unwrap();
            }
            let attempted = std::cell::Cell::new(false);
            let failure = copy_symlink_with(&source, &destination, |observed, to, is_directory| {
                assert_eq!(observed, fs::read_link(&source).unwrap());
                assert_eq!(to, destination.as_std_path());
                assert_eq!(is_directory, directory_target);
                attempted.set(true);
                Err(std::io::Error::other("late native link factory refusal"))
            })
            .expect_err("the selected native recreation failure must propagate");
            assert!(attempted.get());
            assert_eq!(failure.message(), format!("could not recreate the link `{destination}`"));
            assert!(!destination.exists());
            assert_eq!(target.is_dir(), directory_target);
        }
    }

    #[test]
    fn freshening_replaces_an_old_timestamp_without_changing_content_or_creating_missing_files() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let path = Utf8Path::from_path(directory.path()).unwrap().join("cloned");
        fs::write(&path, "preserved bytes").unwrap();
        let old = SystemTime::UNIX_EPOCH + core::time::Duration::from_hours(262_968);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        let now = old + core::time::Duration::from_hours(24);
        freshen_at(&path, now);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), now);
        assert_eq!(fs::read(&path).unwrap(), b"preserved bytes");
        let missing = path.with_file_name("missing");
        freshen_at(&missing, now);
        assert!(!missing.exists());
    }

    #[test]
    fn missing_copy_sources_propagate_the_recorded_walk_error_instead_of_reporting_success() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        let failure = copy_tree_with(
            &root.join("missing-source"),
            &root.join("destination"),
            &root.join("skip"),
            CopyOptions::default(),
            &Reflinks::new(),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "could not read the source tree");
        assert_eq!(fs::read_dir(root.join("destination")).unwrap().count(), 0);
    }
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[cfg(feature = "system-tests")]
    #[test]
    fn global_ignore_child() {
        let Some(home) = std::env::var_os("GAMMA_OWNED_IGNORE_HOME") else {
            return;
        };
        let home = Utf8PathBuf::from_path_buf(home.into()).unwrap();
        let from = home.join("source");
        let to = home.join("copy");
        fs::create_dir(&from).unwrap();
        let init = Command::new("git").arg("-C").arg(&from).args(["init", "--quiet"]).output().unwrap();
        assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
        fs::write(from.join("global-hidden.rs"), "build input").unwrap();
        let ignored = Command::new("git")
            .arg("-C")
            .arg(&from)
            .args(["check-ignore", "--quiet", "global-hidden.rs"])
            .output()
            .unwrap();
        assert!(
            ignored.status.success(),
            "the owned global rule must actually ignore the source: {}",
            String::from_utf8_lossy(&ignored.stderr)
        );
        copy_tree(&from, &to, &to).unwrap();
        assert_eq!(fs::read_to_string(to.join("global-hidden.rs")).unwrap(), "build input");
    }

    #[cfg(feature = "system-tests")]
    #[test]
    fn global_git_ignores_do_not_change_the_copied_build_inputs() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let home = crate::paths::physical(Utf8Path::from_path(directory.path()).unwrap()).unwrap();
        let ignore = home.join("global-ignore");
        fs::write(&ignore, "global-hidden.rs\n").unwrap();
        let config = home.join(".gitconfig");
        fs::write(
            &config,
            format!("[core]\nexcludesFile = \"{}\"\n", ignore.as_str().replace('\\', "/")),
        )
        .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "exec::copy::tests::global_ignore_child", "--nocapture"])
            .env("GAMMA_OWNED_IGNORE_HOME", &home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(home.join("copy").join("global-hidden.rs")).unwrap(),
            "build input"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_successfully_placed_link_is_not_recreated_over_itself() {
        let (_directory, from, to) = tree();
        fs::write(from.join("target-file"), "original").unwrap();
        std::os::unix::fs::symlink("target-file", from.join("link")).unwrap();
        fs::create_dir_all(&to).unwrap();
        copy_entry(&from.join("link"), &to.join("link"), &Reflinks::new()).unwrap();
        assert_eq!(fs::read_link(to.join("link")).unwrap(), std::path::PathBuf::from("target-file"));
        assert!(!to.join("target-file").exists());
    }

    #[cfg(feature = "system-tests")]
    #[test]
    fn copying_an_external_directory_link_never_writes_through_the_copy() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = crate::paths::physical(Utf8Path::from_path(directory.path()).unwrap()).unwrap();
        let from = root.join("from");
        let to = root.join("to");
        let outside = root.join("outside");
        fs::create_dir(&from).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("marker"), "external build input").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, from.join("link")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&outside, from.join("link")).unwrap();
        copy_tree(&from, &to, &to).unwrap();
        assert!(fs::symlink_metadata(to.join("link")).unwrap().is_symlink());
        assert_eq!(fs::read_link(to.join("link")).unwrap(), outside.as_std_path());
        assert_eq!(fs::read_to_string(outside.join("marker")).unwrap(), "external build input");
    }

    fn tree() -> (tempfile::TempDir, Utf8PathBuf, Utf8PathBuf) {
        let temporary = tempfile::tempdir().unwrap();
        let from = Utf8PathBuf::from_path_buf(temporary.path().join("from")).unwrap();
        let to = Utf8PathBuf::from_path_buf(temporary.path().join("to")).unwrap();

        fs::create_dir_all(from.as_std_path()).unwrap();

        (temporary, from, to)
    }

    /// Runs one git command in `root`, reporting whether it worked.
    ///
    /// The tests that need a repository are skipped rather than failed on a machine without git,
    /// since what they cover is a git behaviour and there is nothing to check without it.
    fn git(root: &Utf8Path, arguments: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(root.as_std_path())
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// Builds a repository holding one tracked and one untracked file, both matching an ignore
    /// rule. Returns `false` when git is unavailable.
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn ignored_repository(from: &Utf8Path) -> bool {
        if !git(from, &["init"]) {
            return false;
        }

        fs::write(from.join(".gitignore").as_std_path(), "**/[Bb]in/*\n").unwrap();
        fs::create_dir_all(from.join("src").join("bin").as_std_path()).unwrap();
        fs::write(from.join("src").join("bin").join("helper.rs").as_std_path(), "fn tracked() {}").unwrap();
        fs::write(from.join("src").join("bin").join("scratch.rs").as_std_path(), "fn untracked() {}").unwrap();

        git(from, &["add", "-f", "src/bin/helper.rs"])
    }

    /// A file git tracks is part of the tree whatever an ignore rule says about it, and mutant
    /// discovery walks the tree rather than asking git, so leaving it out of the copy fails the
    /// build over a file the real tree has.
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_tracked_file_is_copied_even_when_an_ignore_rule_matches_it() {
        let (_temporary, from, to) = tree();

        if !ignored_repository(&from) {
            return;
        }

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert_eq!(
            fs::read_to_string(to.join("src").join("bin").join("helper.rs").as_std_path()).unwrap(),
            "fn tracked() {}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_tracked_ignored_file_with_a_non_utf8_name_is_reported() {
        use std::os::unix::ffi::OsStrExt as _;

        let (_temporary, from, to) = tree();

        if !git(&from, &["init"]) {
            return;
        }

        let name = std::ffi::OsStr::from_bytes(b"ignored-\xff.rs");
        fs::write(from.join(".gitignore").as_std_path(), "ignored-*\n").expect("ignore rule");
        fs::write(from.as_std_path().join(name), "fn tracked() {}").expect("tracked file");

        let added = Command::new("git")
            .arg("-C")
            .arg(from.as_std_path())
            .args(["add", "-f", "--"])
            .arg(name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !added {
            return;
        }

        let error = copy_tree(&from, &to, Utf8Path::new("/nowhere")).expect_err("the path cannot be represented in the scratch tree");

        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn an_untracked_ignored_file_is_not_copied() {
        let (_temporary, from, to) = tree();

        if !ignored_repository(&from) {
            return;
        }

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert!(!to.join("src").join("bin").join("scratch.rs").as_std_path().exists());
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn copying_ignored_files_takes_the_untracked_ones_too() {
        let (_temporary, from, to) = tree();

        if !ignored_repository(&from) {
            return;
        }

        copy_tree_with(
            &from,
            &to,
            Utf8Path::new("/nowhere"),
            CopyOptions { copy_ignored: true },
            &Reflinks::new(),
        )
        .unwrap();

        assert!(to.join("src").join("bin").join("helper.rs").as_std_path().exists());
        assert_eq!(
            fs::read_to_string(to.join("src").join("bin").join("scratch.rs").as_std_path()).unwrap(),
            "fn untracked() {}"
        );
    }

    #[test]
    fn repository_excludes_apply_but_search_ignore_files_do_not() {
        let (_temporary, from, to) = tree();
        if !git(&from, &["init"]) {
            return;
        }
        fs::write(from.join(".git/info/exclude"), "excluded.rs\n").unwrap();
        fs::write(from.join(".ignore"), "kept.rs\n").unwrap();
        fs::write(from.join("excluded.rs"), "excluded").unwrap();
        fs::write(from.join("kept.rs"), "kept").unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();
        assert_eq!(fs::read_to_string(to.join("kept.rs")).unwrap(), "kept");
        assert!(!to.join("excluded.rs").exists());

        let all = to.with_file_name("with-ignored");
        copy_tree_with(
            &from,
            &all,
            Utf8Path::new("/nowhere"),
            CopyOptions { copy_ignored: true },
            &Reflinks::new(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(all.join("excluded.rs")).unwrap(), "excluded");
    }

    #[test]
    fn a_parent_repositories_ignore_rules_do_not_hide_source_files() {
        let (_temporary, from, to) = tree();
        let parent = from.parent().unwrap();
        if !git(parent, &["init"]) {
            return;
        }
        fs::write(parent.join(".gitignore"), "from/kept.rs\n").unwrap();
        fs::write(from.join("kept.rs"), "kept").unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();
        assert_eq!(fs::read_to_string(to.join("kept.rs")).unwrap(), "kept");
    }

    /// Outside a repository there is no index to consult and no ignore file worth obeying, so
    /// everything is copied and asking git about it is not allowed to fail the copy.
    #[test]
    fn a_directory_that_is_not_a_repository_is_copied_whole() {
        let (_temporary, from, to) = tree();

        fs::write(from.join(".gitignore").as_std_path(), "**/[Bb]in/*\n").unwrap();
        fs::create_dir_all(from.join("src").join("bin").as_std_path()).unwrap();
        fs::write(from.join("src").join("bin").join("helper.rs").as_std_path(), "fn f() {}").unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert!(to.join("src").join("bin").join("helper.rs").as_std_path().exists());
    }

    /// A tracked file under a directory the copy prunes — build output, or the scratch tree itself
    /// — is still left out; being in the index says nothing about whether copying it is safe.
    #[test]
    fn a_tracked_file_under_a_pruned_directory_is_still_skipped() {
        assert!(is_pruned_anywhere(
            Utf8Path::new("/workspace"),
            Utf8Path::new("target/keep.rs"),
            Utf8Path::new("/workspace/scratch"),
        ));

        assert!(is_pruned_anywhere(
            Utf8Path::new("/workspace"),
            Utf8Path::new("scratch/tree/keep.rs"),
            Utf8Path::new("/workspace/scratch"),
        ));

        assert!(!is_pruned_anywhere(
            Utf8Path::new("/workspace"),
            Utf8Path::new("src/keep.rs"),
            Utf8Path::new("/workspace/scratch"),
        ));
    }

    /// Nothing outside a repository is tracked, and the answer has to be that rather than an
    /// error: a source tree that is not under version control is an ordinary thing to mutate.
    #[test]
    fn asking_a_non_repository_for_its_tracked_files_yields_nothing() {
        let (_temporary, from, _to) = tree();

        assert!(tracked_files(&from).expect("not being a repository is not an error").is_none());
    }

    #[test]
    fn build_output_and_version_control_are_skipped() {
        let (_temporary, from, to) = tree();

        for directory in ["src", "target", ".git", ".jj", "_darcs"] {
            fs::create_dir_all(from.join(directory).as_std_path()).unwrap();
            fs::write(from.join(directory).join("f").as_std_path(), "x").unwrap();
        }

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert!(to.join("src").join("f").as_std_path().exists());

        for skipped in ["target", ".git", ".jj", "_darcs"] {
            assert!(!to.join(skipped).as_std_path().exists(), "{skipped} was copied");
        }
    }

    #[test]
    fn a_nested_target_module_survives() {
        // `src/target/` is an ordinary module name. Only a directory carrying cargo's tag is
        // build output.
        let (_temporary, from, to) = tree();

        fs::create_dir_all(from.join("src").join("target").as_std_path()).unwrap();
        fs::write(from.join("src").join("target").join("mod.rs").as_std_path(), "fn f() {}").unwrap();

        fs::create_dir_all(from.join("nested").join("target").as_std_path()).unwrap();
        fs::write(from.join("nested").join("target").join("CACHEDIR.TAG").as_std_path(), "").unwrap();
        fs::write(from.join("nested").join("target").join("junk").as_std_path(), "x").unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert!(to.join("src").join("target").join("mod.rs").as_std_path().exists());
        assert!(!to.join("nested").join("target").join("junk").as_std_path().exists());
    }

    #[test]
    fn nested_directories_are_recreated() {
        let (_temporary, from, to) = tree();

        fs::create_dir_all(from.join("a").join("b").join("c").as_std_path()).unwrap();
        fs::write(from.join("a").join("b").join("c").join("deep.rs").as_std_path(), "fn f() {}").unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert_eq!(
            fs::read_to_string(to.join("a").join("b").join("c").join("deep.rs").as_std_path()).unwrap(),
            "fn f() {}"
        );
    }

    #[test]
    fn the_scratch_directory_is_not_copied_into_itself() {
        let (_temporary, from, to) = tree();
        let skip = from.join("scratch");

        fs::create_dir_all(skip.as_std_path()).unwrap();
        fs::write(skip.join("f").as_std_path(), "x").unwrap();
        fs::create_dir_all(from.join("src").as_std_path()).unwrap();

        copy_tree(&from, &to, &skip).unwrap();

        assert!(!to.join("scratch").as_std_path().exists());
        assert!(to.join("src").as_std_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_recreated_rather_than_followed() {
        // Following it would materialize whatever it points at, which for a link out of the
        // workspace means copying an arbitrary part of the filesystem.
        let (_temporary, from, to) = tree();
        let outside = from.parent().unwrap().join("outside");

        fs::create_dir_all(outside.as_std_path()).unwrap();
        fs::write(outside.join("secret").as_std_path(), "x").unwrap();

        std::os::unix::fs::symlink(outside.as_std_path(), from.join("link").as_std_path()).unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        let copied = to.join("link");

        assert!(fs::symlink_metadata(copied.as_std_path()).unwrap().is_symlink());
        assert_eq!(fs::read_link(copied.as_std_path()).unwrap(), outside.as_std_path());
    }

    #[cfg(windows)]
    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn a_relative_directory_symlink_is_recreated_as_a_directory_link() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(temporary.path()).expect("utf8");
        let from = root.join("from");
        let to = root.join("to");

        fs::create_dir_all(from.join("sub").as_std_path()).expect("sub");
        fs::create_dir_all(from.join("shared").as_std_path()).expect("shared");
        fs::write(from.join("shared/marker").as_std_path(), "present").expect("marker");

        // Windows stores the target verbatim, and the object manager requires backslashes.
        if let Err(cause) = std::os::windows::fs::symlink_dir(r"..\shared", from.join("sub/link").as_std_path()) {
            if cause.kind() == ErrorKind::PermissionDenied {
                return;
            }

            panic!("create source link: {cause}");
        }

        copy_tree(&from, &to, &to).expect("copy");

        let copied = to.join("sub/link");
        assert!(fs::symlink_metadata(copied.as_std_path()).expect("metadata").is_symlink());
        assert!(copied.as_std_path().is_dir(), "the copied directory link is not traversable");

        // Reading through the link proves it resolves inside the copied tree.
        let through = fs::read_to_string(copied.join("marker").as_std_path()).expect("read through the copied link");

        assert_eq!(through, "present");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cycle_does_not_hang_the_copy() {
        // The old hand-rolled walk followed links and needed a depth cap to survive this.
        let (_temporary, from, to) = tree();

        fs::create_dir_all(from.join("a").as_std_path()).unwrap();
        std::os::unix::fs::symlink(from.as_std_path(), from.join("a").join("loop").as_std_path()).unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert!(fs::symlink_metadata(to.join("a").join("loop").as_std_path()).unwrap().is_symlink());
    }

    #[test]
    fn a_deep_tree_is_copied_whole() {
        // The old walk stopped at 64 levels and returned success, losing everything below.
        let (_temporary, from, to) = tree();
        let mut deep = from.clone();

        for _level in 0..80 {
            deep = deep.join("d");
        }

        fs::create_dir_all(deep.as_std_path()).unwrap();
        fs::write(deep.join("bottom.rs").as_std_path(), "fn f() {}").unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        let landed = to.join(deep.strip_prefix(&from).unwrap());

        assert!(landed.join("bottom.rs").as_std_path().exists());
    }

    #[test]
    fn an_empty_directory_is_preserved() {
        // A build script can expect a directory to exist without anything being in it.
        let (_temporary, from, to) = tree();

        fs::create_dir_all(from.join("empty").as_std_path()).unwrap();

        copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap();

        assert!(to.join("empty").as_std_path().is_dir());
    }

    #[test]
    fn a_missing_source_tree_is_reported() {
        let (_temporary, from, to) = tree();
        let missing = from.join("absent");

        let cause = copy_tree(&missing, &to, Utf8Path::new("/nowhere")).unwrap_err();

        assert!(cause.to_string().contains("could not read the source tree"), "{cause}");
    }

    #[test]
    fn a_destination_entry_that_cannot_be_replaced_is_reported() {
        let (_temporary, from, to) = tree();

        fs::write(from.join("file").as_std_path(), "source").unwrap();
        fs::create_dir_all(to.join("file").as_std_path()).unwrap();

        let cause = copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap_err();

        // The parallel walk records the first failed copy rather than continuing and reporting a
        // later build error about whatever was missing from the scratch tree.
        assert!(cause.to_string().contains("could not copy"), "{cause}");
    }

    /// When several entries fail at nearly the same time — plausible on a multi-core machine, since
    /// the walk copies in parallel — only the first failure recorded is kept and reported; every
    /// later one is a duplicate of essentially the same problem, and showing several at once would
    /// bury the one useful message under repeats of it.
    #[test]
    fn only_the_first_of_several_concurrent_failures_is_kept() {
        let (_temporary, from, to) = tree();

        fs::create_dir_all(to.as_std_path()).unwrap();

        // Enough independent blocked entries, spread across their own directories, that a parallel
        // walk has a real chance of two of them failing before either sees the other quit.
        for index in 0..32 {
            let name = format!("blocked-{index}");

            fs::create_dir_all(from.join(&name).as_std_path()).unwrap();
            fs::write(from.join(&name).join("file").as_std_path(), "source").unwrap();
            fs::create_dir_all(to.join(&name).join("file").as_std_path()).unwrap();
        }

        let cause = copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap_err();

        assert!(cause.to_string().contains("could not copy"), "{cause}");
    }

    /// `record` keeps only the earliest failure so a user chasing a build error sees the actual
    /// cause rather than whichever unrelated sibling entry the parallel walk happened to reach
    /// last; calling it directly, rather than hoping a race lands the right way, is the only way
    /// to prove that second and later calls are genuinely no-ops rather than merely untested.
    #[test]
    fn a_second_recorded_failure_does_not_replace_the_first() {
        let failure: Mutex<Option<Error>> = Mutex::new(None);

        record(&failure, error!("first failure"));
        record(&failure, error!("second failure"));

        let held = failure.into_inner().unwrap();
        let cause = held.expect("a failure was recorded");

        assert!(cause.to_string().contains("first failure"), "{cause}");
    }

    #[test]
    fn pruning_an_entry_without_a_file_name_is_not_a_match() {
        // The root entry has no real file name after it is stripped, and must not be mistaken for
        // a version-control or target directory.
        assert!(!is_pruned(
            Utf8Path::new("/workspace"),
            Utf8Path::new(""),
            Utf8Path::new("/elsewhere"),
        ));
    }

    #[test]
    fn freshening_a_missing_file_is_harmless() {
        let (_temporary, _from, to) = tree();
        let file = to.join("copied");

        fs::create_dir_all(to.as_std_path()).unwrap();
        fs::write(file.as_std_path(), "x").unwrap();
        freshen(&file);
        fs::remove_file(file.as_std_path()).unwrap();
        freshen(&file);

        // Freshening is best-effort metadata repair after a reflink; it must never turn a
        // successful copy into an error just because timestamps cannot be changed.
        assert!(!file.as_std_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_source_entry_is_reported() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let (_temporary, from, to) = tree();
        let name = OsString::from_vec(b"bad-\xff".to_vec());

        fs::write(from.as_std_path().join(name), "x").unwrap();

        let cause = copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap_err();

        // Paths in reports and manifests are UTF-8; a lossy copy would make the later error point
        // at a name the user cannot match back to the source tree.
        assert!(cause.to_string().contains("not valid UTF-8"), "{cause}");
    }

    /// The scratch tree's own destination has to be creatable before anything is copied into it; if
    /// a plain file already sits where a directory of that name is needed, the failure has to be
    /// reported up front rather than surfacing later as a confusing per-file copy error.
    #[test]
    fn a_destination_root_blocked_by_a_file_is_reported() {
        let (_temporary, from, to) = tree();

        // `to` is not created by `tree()`; putting a plain file there instead means the very first
        // thing `copy_tree` does, creating its own destination, has nowhere to go.
        fs::write(to.as_std_path(), "not a directory").unwrap();

        let cause = copy_tree(&from, &to, Utf8Path::new("/nowhere")).unwrap_err();

        assert!(cause.to_string().contains("could not create the scratch tree"), "{cause}");
    }

    /// A source entry the walker named but which vanished before it could be copied — a file
    /// deleted out from under a concurrent build, say — is reported by name rather than treated as
    /// though it had never existed, so the missing file in the resulting build failure can be
    /// traced back to a real cause instead of an unrelated compile error.
    #[test]
    fn copying_an_entry_that_no_longer_exists_is_reported() {
        let (_temporary, from, to) = tree();
        let gone = from.join("was-here");

        let cause = copy_entry(&gone, &to.join("was-here"), &Reflinks::new()).unwrap_err();

        assert!(cause.to_string().contains("could not read"), "{cause}");
    }

    /// Copying a directory whose destination cannot be created — because a plain file already
    /// occupies that name — has to fail with a named error rather than silently doing nothing,
    /// which would leave the scratch tree missing a directory the build expects to find.
    #[test]
    fn copying_a_directory_blocked_by_a_file_is_reported() {
        let (_temporary, from, to) = tree();

        fs::create_dir_all(from.join("adir").as_std_path()).unwrap();
        fs::create_dir_all(to.as_std_path()).unwrap();
        fs::write(to.join("adir").as_std_path(), "blocking file").unwrap();

        let cause = copy_entry(&from.join("adir"), &to.join("adir"), &Reflinks::new()).unwrap_err();

        assert!(cause.to_string().contains("could not create"), "{cause}");
    }

    /// A file's parent directory is created on demand rather than assumed to already exist, since
    /// the walk copies entries in parallel with no ordering between a file and its own directory.
    /// If that parent cannot be created — a plain file sits where it belongs — the failure has to
    /// be reported rather than silently dropping the file from the copy.
    #[test]
    fn a_files_parent_blocked_by_a_file_is_reported() {
        let (_temporary, from, to) = tree();

        fs::write(from.join("leaf").as_std_path(), "source").unwrap();
        fs::create_dir_all(to.as_std_path()).unwrap();
        fs::write(to.join("blocker").as_std_path(), "blocking file").unwrap();

        let cause = copy_entry(&from.join("leaf"), &to.join("blocker").join("leaf"), &Reflinks::new()).unwrap_err();

        assert!(cause.to_string().contains("could not create"), "{cause}");
    }

    /// A file whose parent has not been created yet is still copied: the parallel walk has no
    /// ordering between a file and its directory, so the common-path copy that skips the per-file
    /// `create_dir_all` must fall back to creating the parent and retrying rather than dropping the
    /// file. Without the retry a file reached before its directory would vanish from the copy.
    #[test]
    fn a_files_missing_parent_is_created_on_demand() {
        let (_temporary, from, to) = tree();

        fs::write(from.join("leaf").as_std_path(), "source").unwrap();
        fs::create_dir_all(to.as_std_path()).unwrap();

        // `to/nested` deliberately does not exist yet.
        copy_entry(&from.join("leaf"), &to.join("nested").join("leaf"), &Reflinks::new()).unwrap();

        assert_eq!(fs::read_to_string(to.join("nested").join("leaf").as_std_path()).unwrap(), "source");
    }

    /// A symlink's target has to be read before it can be recreated, and a source that no longer
    /// names a link at all — removed, or never one to begin with, between the walk seeing it and
    /// the copy reaching it — must be reported rather than silently skipped, which would leave a
    /// gap in the copy nothing else explains.
    #[cfg(unix)]
    #[test]
    fn a_symlink_whose_target_can_no_longer_be_read_is_reported() {
        let (_temporary, from, to) = tree();
        let missing = from.join("not-a-link");

        let cause = copy_symlink(&missing, &to.join("not-a-link")).unwrap_err();

        assert!(cause.to_string().contains("could not read the link"), "{cause}");
    }

    /// Recreating a symlink at a destination that already exists has to fail rather than silently
    /// leaving whatever was there, since two entries in the walk could otherwise race to claim the
    /// same path and only one error would ever be visible if this were not checked.
    #[cfg(unix)]
    #[test]
    fn recreating_a_symlink_over_an_existing_entry_is_reported() {
        let (_temporary, from, to) = tree();
        let target = from.join("target-file");

        fs::write(target.as_std_path(), "x").unwrap();
        std::os::unix::fs::symlink(target.as_std_path(), from.join("link").as_std_path()).unwrap();
        fs::create_dir_all(to.as_std_path()).unwrap();
        fs::write(to.join("link").as_std_path(), "already here").unwrap();

        let cause = copy_symlink(&from.join("link"), &to.join("link")).unwrap_err();

        assert!(cause.to_string().contains("could not recreate the link"), "{cause}");
    }

    /// Clone capability is shared within one operation and forgotten before the next.
    #[test]
    fn reflink_capability_is_scoped_to_one_operation() {
        let operation = Reflinks::new();
        let same_operation = operation.clone();
        let later_operation = Reflinks::new();

        operation.unsupported();

        assert!(!same_operation.worth_trying(), "all copy paths in one operation share the latch");
        assert_eq!(
            later_operation.worth_trying(),
            reflink_supported(),
            "a later operation must probe its current filesystem independently"
        );
    }

    #[test]
    fn visible_vcs_metadata_walks_every_ancestor_once_and_returns_sorted_markers() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(temporary.path().to_path_buf()).expect("UTF-8 temporary path");
        let nested = root.join("workspace").join("crate").join("src");
        let git = root.join(".git");
        let hg = root.join("workspace").join(".hg");
        fs::create_dir_all(nested.as_std_path()).expect("nested source");
        fs::create_dir_all(git.as_std_path()).expect("git marker");
        fs::create_dir_all(hg.as_std_path()).expect("hg marker");

        let found = visible_vcs_metadata(&nested);
        let mut expected = vec![
            crate::paths::physical(&git).expect("physical git marker"),
            crate::paths::physical(&hg).expect("physical hg marker"),
        ];
        expected.sort();

        assert_eq!(found, expected);
    }
}
