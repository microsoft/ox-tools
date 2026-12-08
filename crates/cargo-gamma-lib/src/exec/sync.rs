// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Delta synchronization of a scratch tree against the source workspace.
//!
//! Instead of deleting and recopying the entire tree on each campaign, this module compares the
//! existing scratch tree against the source and applies only the necessary changes: new files are
//! copied, changed files are replaced, stale files are removed, and unchanged files are left in
//! place with their original mtimes — preserving Cargo's fingerprint validity for inputs that did
//! not change.

use core::convert::identity;
use std::collections::HashSet;
use std::fs::{self, File, FileTimes};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::sync::Mutex;
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};
use ignore::{WalkBuilder, WalkState};
use walkdir::WalkDir;

use crate::Result;
use crate::error::{Error, error};
use crate::exec::copy::{CopyOptions, Reflinks, copy_tree_with, is_pruned, tracked_files};

/// Outcome of a delta synchronization attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The existing tree was updated in place.
    Synchronized,
    /// The existing tree was unsuitable and a full copy was performed instead.
    FreshCopy,
}

const SYNC_SENTINEL: &str = ".gamma-sync-ok";

#[must_use]
pub fn sentinel(root: &Utf8Path) -> Utf8PathBuf {
    root.parent().unwrap_or(root).join(SYNC_SENTINEL)
}

pub fn mark_consistent(root: &Utf8Path) {
    let path = sentinel(root);
    let _written = fs::write(path.as_std_path(), "1");
}

#[must_use]
pub fn is_consistent(root: &Utf8Path) -> bool {
    let path = sentinel(root);
    matches!(fs::read(path.as_std_path()), Ok(content) if content == b"1")
}

fn clear_sentinel(root: &Utf8Path) -> Result<()> {
    clear_sentinel_with(root, |path| fs::remove_file(path.as_std_path()))
}

/// Clears the reset sentinel through the supplied removal operation, preserving native error policy.
fn clear_sentinel_with(root: &Utf8Path, remove: impl FnOnce(&Utf8Path) -> std::io::Result<()>) -> Result<()> {
    let path = sentinel(root);
    match remove(&path) {
        Ok(()) => Ok(()),
        Err(cause) if cause.kind() == ErrorKind::NotFound => Ok(()),
        Err(cause) => {
            Err(error!("could not invalidate scratch consistency at `{path}`; close files held open there and retry").caused_by(cause))
        }
    }
}

/// Attempts to delta-synchronize `source` into `existing_root`.
///
/// If the existing tree is unsuitable (inconsistent from a prior interrupted run, or not a
/// directory), falls back to removing it and performing a fresh copy.
///
/// Returns which path was taken so the caller can emit appropriate diagnostics.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn sync_or_copy(source: &Utf8Path, root: &Utf8Path, skip: &Utf8Path, options: CopyOptions) -> Result<SyncOutcome> {
    sync_or_copy_with_delta(source, root, skip, options, delta_sync)
}

pub fn sync_or_copy_with_delta(
    source: &Utf8Path,
    root: &Utf8Path,
    skip: &Utf8Path,
    options: CopyOptions,
    synchronize: impl FnOnce(&Utf8Path, &Utf8Path, &Utf8Path, CopyOptions, &Reflinks) -> Result<()>,
) -> Result<SyncOutcome> {
    sync_or_copy_with_cleanup(source, root, skip, options, synchronize, |root| fs::remove_dir_all(root))
}

pub fn sync_or_copy_with_cleanup(
    source: &Utf8Path,
    root: &Utf8Path,
    skip: &Utf8Path,
    options: CopyOptions,
    synchronize: impl FnOnce(&Utf8Path, &Utf8Path, &Utf8Path, CopyOptions, &Reflinks) -> Result<()>,
    clear: impl FnOnce(&Utf8Path) -> std::io::Result<()>,
) -> Result<SyncOutcome> {
    sync_or_copy_using(source, root, skip, options, synchronize, clear, copy_tree_with)
}

pub fn sync_or_copy_using(
    source: &Utf8Path,
    root: &Utf8Path,
    skip: &Utf8Path,
    options: CopyOptions,
    synchronize: impl FnOnce(&Utf8Path, &Utf8Path, &Utf8Path, CopyOptions, &Reflinks) -> Result<()>,
    clear: impl FnOnce(&Utf8Path) -> std::io::Result<()>,
    copy: impl Fn(&Utf8Path, &Utf8Path, &Utf8Path, CopyOptions, &Reflinks) -> Result<()>,
) -> Result<SyncOutcome> {
    sync_or_copy_with_sentinel((source, root, skip), options, synchronize, clear, copy, clear_sentinel)
}

/// Invalidates a trusted scratch tree before changing it, stopping if invalidation fails.
///
/// Consistency is restored only after the complete synchronization or replacement copy succeeds.
fn sync_or_copy_with_sentinel(
    (source, root, skip): (&Utf8Path, &Utf8Path, &Utf8Path),
    options: CopyOptions,
    synchronize: impl FnOnce(&Utf8Path, &Utf8Path, &Utf8Path, CopyOptions, &Reflinks) -> Result<()>,
    clear: impl FnOnce(&Utf8Path) -> std::io::Result<()>,
    copy: impl Fn(&Utf8Path, &Utf8Path, &Utf8Path, CopyOptions, &Reflinks) -> Result<()>,
    invalidate: impl FnOnce(&Utf8Path) -> Result<()>,
) -> Result<SyncOutcome> {
    // Taken once for the whole operation and shared by both the delta path and the fresh copy it
    // may fall back to: they write to the same tree, so what one of them learns about cloning there
    // is exactly what the other needs to know.
    let reflinks = Reflinks::new();

    if !root.as_std_path().is_dir() {
        copy(source, root, skip, options, &reflinks)?;

        mark_consistent(root);
        return Ok(SyncOutcome::FreshCopy);
    }

    if !is_consistent(root) {
        // Prior run was interrupted — cannot trust what is there. Remove and resync.
        clear(root).map_err(|cause| error!("could not clear the inconsistent scratch tree at `{root}`").caused_by(cause))?;
        copy(source, root, skip, options, &reflinks)?;

        mark_consistent(root);
        return Ok(SyncOutcome::FreshCopy);
    }

    // The tree looks consistent — attempt delta sync.
    invalidate(root)?;

    match synchronize(source, root, skip, options, &reflinks) {
        Ok(()) => {
            mark_consistent(root);
            Ok(SyncOutcome::Synchronized)
        }
        Err(delta_failure) => {
            // Delta sync failed. Remove everything and do a clean sync to restore correctness.
            clear(root).map_err(|cause| {
                error!(
                    "could not clear the scratch tree at `{root}` after synchronization failed ({delta_failure}); \
                     close files held open in the scratch tree and retry"
                )
                .caused_by(cause)
            })?;
            copy(source, root, skip, options, &reflinks)?;

            mark_consistent(root);
            Ok(SyncOutcome::FreshCopy)
        }
    }
}

/// Performs the actual delta synchronization.
///
/// Walks the source tree (with the same ignore/selection semantics as the full copy) to discover
/// what should be in the scratch tree, then:
/// 1. Removes stale entries that no longer exist in the source.
/// 2. Copies new entries and replaces changed entries.
/// 3. Leaves unchanged entries untouched (preserving their mtimes for Cargo).
pub fn delta_sync(source: &Utf8Path, root: &Utf8Path, skip: &Utf8Path, options: CopyOptions, reflinks: &Reflinks) -> Result<()> {
    // Collect the set of relative paths the source tree produces.
    let expected = collect_source_entries(source, skip, options)?;

    // Remove old spellings before copying: on case-insensitive filesystems, the new spelling may
    // otherwise compare equal to the old file and then be deleted by stale cleanup.
    remove_stale(root, &expected)?;

    sync_entries_in_order(expected.iter(), |relative| {
        let src = source.join(relative);
        let dst = root.join(relative);
        sync_entry(&src, &dst, reflinks)
    })?;

    Ok(())
}

/// Orders supplied entries parent-first before invoking synchronization, stopping on its first error.
fn sync_entries_in_order<'a>(
    entries: impl IntoIterator<Item = &'a Utf8PathBuf>,
    mut sync: impl FnMut(&Utf8Path) -> Result<()>,
) -> Result<()> {
    // Synchronize parents before their descendants so type mismatches cannot redirect writes.
    let mut ordered: Vec<_> = entries.into_iter().collect();
    ordered.sort_unstable_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    for relative in ordered {
        sync(relative)?;
    }
    Ok(())
}

/// Collects relative paths from the source tree using the same walk logic as `copy_tree_with`.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn collect_source_entries(source: &Utf8Path, skip: &Utf8Path, options: CopyOptions) -> Result<HashSet<Utf8PathBuf>> {
    collect_source_entries_with(source, skip, options, tracked_files)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkSetting {
    Hidden,
    Parents,
    RequireGit,
    GitIgnore,
    GitExclude,
    GitGlobal,
    Ignore,
    FollowLinks,
}

fn configure_source_walk(options: CopyOptions, mut configure: impl FnMut(WalkSetting, bool)) {
    for (setting, enabled) in [
        (WalkSetting::Hidden, false),
        (WalkSetting::Parents, false),
        (WalkSetting::RequireGit, true),
        (WalkSetting::GitIgnore, !options.copy_ignored),
        (WalkSetting::GitExclude, !options.copy_ignored),
        (WalkSetting::GitGlobal, false),
        (WalkSetting::Ignore, false),
        (WalkSetting::FollowLinks, false),
    ] {
        configure(setting, enabled);
    }
}

pub fn collect_source_entries_with(
    source: &Utf8Path,
    skip: &Utf8Path,
    options: CopyOptions,
    tracked: impl FnOnce(&Utf8Path) -> Result<Option<Vec<Utf8PathBuf>>>,
) -> Result<HashSet<Utf8PathBuf>> {
    let entries: Mutex<HashSet<Utf8PathBuf>> = Mutex::new(HashSet::new());
    let failure: Mutex<Option<Error>> = Mutex::new(None);

    let mut builder = WalkBuilder::new(source.as_std_path());

    configure_source_walk(options, |setting, enabled| {
        let _builder = match setting {
            WalkSetting::Hidden => builder.hidden(enabled),
            WalkSetting::Parents => builder.parents(enabled),
            WalkSetting::RequireGit => builder.require_git(enabled),
            WalkSetting::GitIgnore => builder.git_ignore(enabled),
            WalkSetting::GitExclude => builder.git_exclude(enabled),
            WalkSetting::GitGlobal => builder.git_global(enabled),
            WalkSetting::Ignore => builder.ignore(enabled),
            WalkSetting::FollowLinks => builder.follow_links(enabled),
        };
    });

    let root = source.to_owned();
    let excluded = skip.to_owned();

    builder.build_parallel().run(|| {
        let root = root.clone();
        let excluded = excluded.clone();
        let entries = &entries;
        let failure = &failure;

        Box::new(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(cause) => {
                    record_walk_failure(failure, cause);
                    return WalkState::Quit;
                }
            };

            collect_source_entry(entry.path(), &root, &excluded, entries, failure)
        })
    });

    if let Some(cause) = failure.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return collection_failure(cause);
    }

    let mut result = entries.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);

    // Include tracked files that the ignore walk may have skipped, same as copy_tracked does.
    if let Some(tracked) = tracked(source)? {
        restore_tracked_entries(&mut result, source, skip, tracked, source_entry_exists);
    }

    Ok(result)
}

fn collect_source_entry(
    path: &std::path::Path,
    root: &Utf8Path,
    excluded: &Utf8Path,
    entries: &Mutex<HashSet<Utf8PathBuf>>,
    failure: &Mutex<Option<Error>>,
) -> WalkState {
    let Some(path) = source_path(path, failure) else {
        return WalkState::Quit;
    };
    let Ok(relative) = path.strip_prefix(root) else {
        return WalkState::Continue;
    };
    if is_walk_root(relative) {
        return WalkState::Continue;
    }
    if pruned_entry(path, relative, excluded) {
        return WalkState::Skip;
    }
    let mut set = entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let _inserted = set.insert(relative.to_owned());
    WalkState::Continue
}

fn restore_tracked_entries(
    result: &mut HashSet<Utf8PathBuf>,
    source: &Utf8Path,
    skip: &Utf8Path,
    tracked: Vec<Utf8PathBuf>,
    mut exists: impl FnMut(&Utf8Path) -> bool,
) {
    for relative in tracked {
        if tracked_path_allowed(source, &relative, skip) && exists(&source.join(&relative)) {
            let _inserted = result.insert(relative);
        }
    }
}

/// Returns whether any directory on the way to `relative` is one the sync leaves out.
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

/// Synchronizes one source entry to the scratch tree.
///
/// For files: copies if new or if length, permissions, or contents changed. Unchanged files are
/// left in place so their modification times continue to preserve Cargo fingerprints.
/// For directories: creates if missing.
/// For symlinks: recreates if target differs.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn sync_entry(source: &Utf8Path, destination: &Utf8Path, reflinks: &Reflinks) -> Result<()> {
    let src_meta = fs::symlink_metadata(source.as_std_path()).map_err(|cause| error!("could not read `{source}`").caused_by(cause))?;

    if src_meta.is_dir() {
        return sync_directory(destination, || fs::symlink_metadata(destination.as_std_path()));
    }

    if src_meta.is_symlink() {
        return sync_symlink(source, destination);
    }

    // Regular file.
    sync_file(source, destination, &src_meta, reflinks)
}

/// Synchronizes a directory while replacing only its initial destination-metadata query.
fn sync_directory(destination: &Utf8Path, inspect: impl FnOnce() -> std::io::Result<fs::Metadata>) -> Result<()> {
    sync_directory_with(
        destination,
        || inspect().map(|metadata| metadata.is_dir()),
        remove_stale_entry,
        |path| fs::create_dir_all(path.as_std_path()),
    )
}

fn sync_directory_with(
    destination: &Utf8Path,
    inspect: impl FnOnce() -> std::io::Result<bool>,
    remove: impl FnOnce(&Utf8Path) -> std::io::Result<()>,
    create: impl FnOnce(&Utf8Path) -> std::io::Result<()>,
) -> Result<()> {
    match inspect() {
        Ok(true) => return Ok(()),
        Ok(false) => {
            // A symlink or other non-directory where a directory should be — replace it.
            remove(destination).map_err(|cause| error!("could not remove stale entry at `{destination}`").caused_by(cause))?;
        }
        Err(cause) if is_not_found(&cause) => {}
        Err(cause) => return Err(error!("could not inspect `{destination}`").caused_by(cause)),
    }
    create(destination).map_err(|cause| error!("could not create `{destination}`").caused_by(cause))?;
    Ok(())
}

/// Synchronizes a regular file, preserving mtime for unchanged files.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn sync_file(source: &Utf8Path, destination: &Utf8Path, src_meta: &fs::Metadata, reflinks: &Reflinks) -> Result<()> {
    sync_file_with(
        destination,
        || inspect_destination(destination, identity),
        |metadata| file_differs(source, destination, src_meta, metadata),
        |_directory| remove_destination(destination),
        || {
            prepare_parent(destination)?;
            // Reflinks require an absent destination; ordinary copying can still overwrite a
            // writable file when the containing directory does not permit deleting it.
            let _removed = fs::remove_file(destination);
            copy_file_for_sync(source, destination, reflinks)
        },
    )
}

enum FileDestination<M> {
    File(M),
    Directory,
    Link,
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn inspect_destination<M>(destination: &Utf8Path, file: impl FnOnce(fs::Metadata) -> M) -> std::io::Result<FileDestination<M>> {
    fs::symlink_metadata(destination).map(|metadata| {
        if metadata.is_symlink() {
            FileDestination::Link
        } else if metadata.is_dir() {
            FileDestination::Directory
        } else {
            FileDestination::File(file(metadata))
        }
    })
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn remove_destination(destination: &Utf8Path) -> std::io::Result<()> {
    if matches!(inspect_destination(destination, drop)?, FileDestination::Directory) {
        fs::remove_dir_all(destination)
    } else {
        remove_stale_entry(destination)
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn prepare_parent(destination: &Utf8Path) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|cause| error!("could not create `{parent}`").caused_by(cause))?;
    }
    Ok(())
}

fn sync_file_with<M>(
    destination: &Utf8Path,
    inspect: impl FnOnce() -> std::io::Result<FileDestination<M>>,
    differs: impl FnOnce(&M) -> Result<bool>,
    remove: impl FnOnce(bool) -> std::io::Result<()>,
    copy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let needs_copy = match inspect() {
        Err(cause) if is_not_found(&cause) => true,
        Err(cause) => return Err(error!("could not inspect `{destination}`").caused_by(cause)),
        Ok(FileDestination::File(metadata)) => differs(&metadata)?,
        Ok(kind) => {
            let directory = matches!(kind, FileDestination::Directory);
            remove(directory).map_err(|cause| {
                let kind = if directory { "directory" } else { "entry" };
                error!("could not remove stale {kind} at `{destination}`").caused_by(cause)
            })?;
            true
        }
    };
    if needs_copy {
        copy()?;
    }
    Ok(())
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn file_differs(source: &Utf8Path, destination: &Utf8Path, src: &fs::Metadata, dst: &fs::Metadata) -> Result<bool> {
    if different_lengths(src, dst) {
        return Ok(true);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        if src.mode() != dst.mode() {
            return Ok(true);
        }
    }

    if src.permissions().readonly() != dst.permissions().readonly() {
        return Ok(true);
    }

    same_contents(source, destination).map(|same| !same)
}

fn same_contents(left: &Utf8Path, right: &Utf8Path) -> Result<bool> {
    let left = File::open(left.as_std_path()).map_err(|cause| error!("could not read `{left}`").caused_by(cause))?;
    let right = File::open(right.as_std_path()).map_err(|cause| error!("could not read `{right}`").caused_by(cause))?;

    readers_have_same_contents(left, right).map_err(|cause| error!("could not compare scratch input").caused_by(cause))
}

fn readers_have_same_contents(left: impl Read, right: impl Read) -> std::io::Result<bool> {
    let mut left = BufReader::with_capacity(
        // #[gamma::skip(arith.mul_to_add, literal.int_decrement, literal.int_increment, literal.int_to_one, tag = "equivalent", reason = "These capacities stay positive; comparing and consuming the shared prefix makes file equality independent of chunk size.")]
        16 * 1024,
        left,
    );
    let mut right = BufReader::with_capacity(
        // #[gamma::skip(arith.mul_to_add, literal.int_decrement, literal.int_increment, literal.int_to_one, tag = "equivalent", reason = "These capacities stay positive; comparing and consuming the shared prefix makes file equality independent of chunk size.")]
        16 * 1024,
        right,
    );

    loop {
        let (compared, left_eof, right_eof, equal) = {
            let left_buffer = left.fill_buf()?;
            let right_buffer = right.fill_buf()?;
            let compared = left_buffer.len().min(right_buffer.len());
            (
                compared,
                left_buffer.is_empty(),
                right_buffer.is_empty(),
                left_buffer[..compared] == right_buffer[..compared],
            )
        };

        // #[gamma::skip(logical.or_remove_right, tag = "timeout", reason = "the campaign comparison stalled when unequal end-of-file states no longer ended the scan")]
        if !equal || left_eof != right_eof {
            return Ok(false);
        }
        // #[gamma::skip(cond.always_false, tag = "timeout", reason = "the comparison must stop once both files reach end of input")]
        if left_eof {
            return Ok(true);
        }

        left.consume(compared);
        right.consume(compared);
    }
}

/// Synchronizes a symlink. Recreates it if the target changed or if the destination is not a link.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn sync_symlink(source: &Utf8Path, destination: &Utf8Path) -> Result<()> {
    sync_symlink_with(source, destination, super::copy::create_symlink)
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn sync_symlink_with(
    source: &Utf8Path,
    destination: &Utf8Path,
    create: impl FnOnce(&std::path::Path, &std::path::Path, bool) -> std::io::Result<()>,
) -> Result<()> {
    sync_link(
        destination,
        || fs::read_link(source).map_err(|cause| error!("could not read the link `{source}`").caused_by(cause)),
        || inspect_destination(destination, drop),
        || fs::read_link(destination),
        |_directory| remove_destination(destination),
        |target| {
            prepare_parent(destination)?;
            #[cfg(windows)]
            let directory = source_link_targets_directory(source, target);
            #[cfg(not(windows))]
            let directory = false;
            create(target, destination.as_std_path(), directory)
                .map_err(|cause| error!("could not recreate the link `{destination}`").caused_by(cause))
        },
    )
}

fn sync_link(
    destination: &Utf8Path,
    source_target: impl FnOnce() -> Result<std::path::PathBuf>,
    inspect: impl FnOnce() -> std::io::Result<FileDestination<()>>,
    destination_target: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
    remove: impl FnOnce(bool) -> std::io::Result<()>,
    create: impl FnOnce(&std::path::Path) -> Result<()>,
) -> Result<()> {
    let target = source_target()?;
    let previous = match inspect() {
        Err(cause) if is_not_found(&cause) => None,
        Err(cause) => return Err(error!("could not inspect `{destination}`").caused_by(cause)),
        Ok(FileDestination::Link) => {
            if destination_target().is_ok_and(|previous| previous == target) {
                return Ok(());
            }
            Some(false)
        }
        Ok(kind) => Some(matches!(kind, FileDestination::Directory)),
    };
    if let Some(directory) = previous {
        remove(directory).map_err(|cause| {
            let kind = if directory { "directory" } else { "entry" };
            error!("could not remove stale {kind} at `{destination}`").caused_by(cause)
        })?;
    }
    create(&target)
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn copy_file_for_sync(source: &Utf8Path, destination: &Utf8Path, reflinks: &Reflinks) -> Result<()> {
    copy_file_for_sync_with(source, destination, reflinks, |source, destination| {
        reflink_copy::reflink(source, destination)
    })
}

pub fn copy_file_for_sync_with(
    source: &Utf8Path,
    destination: &Utf8Path,
    reflinks: &Reflinks,
    mut clone_file: impl FnMut(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Result<()> {
    copy_file_for_sync_with_stamp(source, destination, reflinks, SystemTime::now(), &mut clone_file, stamp_mtime)
}

pub fn copy_file_for_sync_with_stamp(
    source: &Utf8Path,
    destination: &Utf8Path,
    reflinks: &Reflinks,
    copied_at: SystemTime,
    mut clone_file: impl FnMut(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
    mut stamp: impl FnMut(&Utf8Path, SystemTime) -> Result<()>,
) -> Result<()> {
    if should_try_reflink(reflinks) {
        match clone_file(source.as_std_path(), destination.as_std_path()) {
            Ok(()) => {
                stamp(destination, copied_at)?;
                return Ok(());
            }
            Err(cause) if is_not_found(&cause) => {
                return copy_failure(source, destination, cause);
            }
            Err(_unsupported) => {
                mark_reflinks_unsupported(reflinks);
                let _removed = fs::remove_file(destination.as_std_path());
            }
        }
    }

    let _bytes = fs::copy(source.as_std_path(), destination.as_std_path())
        .map_err(|cause| error!("could not copy `{source}` to `{destination}`").caused_by(cause))?;

    stamp(destination, copied_at)?;

    Ok(())
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn stamp_mtime(path: &Utf8Path, time: SystemTime) -> Result<()> {
    let file = File::options()
        .write(true)
        .open(path.as_std_path())
        .map_err(|cause| error!("could not open copied file `{path}`").caused_by(cause))?;
    file.set_times(FileTimes::new().set_modified(time))
        .map_err(|cause| error!("could not freshen copied file `{path}`").caused_by(cause))
}

/// Removes entries from the scratch tree that are not in the expected set.
///
/// Walks the scratch tree and removes anything not present in the source. Directories are handled
/// bottom-up: empty directories left after file removal are pruned.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn remove_stale<S: std::hash::BuildHasher>(root: &Utf8Path, expected: &HashSet<Utf8PathBuf, S>) -> Result<()> {
    remove_stale_with_directory(root, expected, |path| fs::remove_dir(path.as_std_path()))
}

pub fn remove_stale_with_directory<S: std::hash::BuildHasher>(
    root: &Utf8Path,
    expected: &HashSet<Utf8PathBuf, S>,
    remove_directory: impl FnMut(&Utf8Path) -> std::io::Result<()>,
) -> Result<()> {
    let entries = WalkDir::new(root.as_std_path()).into_iter().map(|entry| {
        let entry = entry.map_err(|cause| error!("could not read the scratch tree at `{root}`").caused_by(cause))?;
        let directory = walk_entry_is_directory(&entry);
        Ok((entry.into_path(), directory))
    });
    remove_stale_with(root, expected, entries, remove_stale_entry, remove_directory)
}

fn remove_stale_with<S: std::hash::BuildHasher>(
    root: &Utf8Path,
    expected: &HashSet<Utf8PathBuf, S>,
    entries: impl IntoIterator<Item = Result<(std::path::PathBuf, bool)>>,
    mut remove_file: impl FnMut(&Utf8Path) -> std::io::Result<()>,
    mut remove_directory: impl FnMut(&Utf8Path) -> std::io::Result<()>,
) -> Result<()> {
    let (stale_files, mut stale_dirs) = stale_inventory(root, expected, entries)?;

    // Remove stale files first.
    for file in &stale_files {
        remove_file(file)
            .or_else(ignore_not_found)
            .map_err(|cause| error!("could not remove stale file `{file}`").caused_by(cause))?;
    }

    // Remove stale directories deepest-first so that parents are empty when reached.

    sort_stale_directories(&mut stale_dirs);
    for dir in &stale_dirs {
        // Only remove if truly empty (children may have been expected).
        match remove_directory(dir) {
            Ok(()) => {}
            Err(cause) if is_not_found(&cause) => {}
            // Not empty — some children were expected; leave it.
            Err(cause) if directory_has_expected_children(&cause) => {}
            Err(cause) => {
                return stale_directory_failure(dir, cause);
            }
        }
    }

    Ok(())
}

/// Classifies stale paths without removing them; the caller owns file and child-first directory removal.
fn stale_inventory<S: std::hash::BuildHasher>(
    root: &Utf8Path,
    expected: &HashSet<Utf8PathBuf, S>,
    entries: impl IntoIterator<Item = Result<(std::path::PathBuf, bool)>>,
) -> Result<(Vec<Utf8PathBuf>, Vec<Utf8PathBuf>)> {
    let mut files = Vec::new();
    let mut directories = Vec::new();
    'entries: for entry in entries {
        let (path, directory) = entry?;
        let Ok(path) = Utf8PathBuf::from_path_buf(path) else {
            continue 'entries;
        };
        let Ok(relative) = path.strip_prefix(root) else {
            continue 'entries;
        };
        if is_walk_root(relative) {
            continue 'entries;
        }
        if !expected.contains(relative) {
            if directory {
                directories.push(path);
            } else {
                files.push(path);
            }
        }
    }
    Ok((files, directories))
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn record_walk_failure(failure: &Mutex<Option<Error>>, cause: ignore::Error) {
    record(failure, error!("could not read the source tree").caused_by(cause));
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn record_invalid_path(failure: &Mutex<Option<Error>>, path: &std::path::Path) {
    record(
        failure,
        error!("`{}` is not valid UTF-8 and cannot be synchronized", path.display()),
    );
}

fn source_path<'a>(path: &'a std::path::Path, failure: &Mutex<Option<Error>>) -> Option<&'a Utf8Path> {
    let source = Utf8Path::from_path(path);
    if source.is_none() {
        record_invalid_path(failure, path);
    }
    source
}

fn is_walk_root(relative: &Utf8Path) -> bool {
    relative.as_str().is_empty()
}

fn pruned_entry(path: &Utf8Path, relative: &Utf8Path, excluded: &Utf8Path) -> bool {
    is_pruned(path, relative, excluded)
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn collection_failure<T>(cause: Error) -> Result<T> {
    Err(cause)
}

#[must_use]
pub fn tracked_path_allowed(source: &Utf8Path, relative: &Utf8Path, skip: &Utf8Path) -> bool {
    !is_pruned_anywhere(source, relative, skip)
}

fn source_entry_exists(path: &Utf8Path) -> bool {
    fs::symlink_metadata(path.as_std_path()).is_ok()
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn remove_stale_entry(path: &Utf8Path) -> std::io::Result<()> {
    match fs::remove_file(path.as_std_path()) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => fs::remove_dir(path.as_std_path()),
        #[cfg(not(windows))]
        Err(cause) => Err(cause),
    }
}

#[must_use]
pub fn metadata_is_directory(metadata: &fs::Metadata) -> bool {
    metadata.is_dir()
}

#[must_use]
pub fn metadata_is_symlink(metadata: &fs::Metadata) -> bool {
    metadata.is_symlink()
}

fn different_lengths(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.len() != right.len()
}

#[cfg_attr(coverage_nightly, coverage(off))]
#[must_use]
pub fn link_target_differs(destination: &Utf8Path, source_target: &std::path::Path) -> bool {
    match fs::read_link(destination.as_std_path()) {
        Ok(target) => target != source_target,
        Err(_) => true,
    }
}

#[cfg(any(windows, feature = "internals", all(test, not(miri))))]
#[must_use]
pub fn source_link_targets_directory(source: &Utf8Path, target: &std::path::Path) -> bool {
    source
        .parent()
        .map_or_else(|| target.is_dir(), |parent| parent.as_std_path().join(target).is_dir())
}

fn should_try_reflink(reflinks: &Reflinks) -> bool {
    reflinks.worth_trying()
}

fn is_not_found(cause: &std::io::Error) -> bool {
    cause.kind() == ErrorKind::NotFound
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn copy_failure<T>(source: &Utf8Path, destination: &Utf8Path, cause: std::io::Error) -> Result<T> {
    Err(error!("could not copy `{source}` to `{destination}`").caused_by(cause))
}

fn mark_reflinks_unsupported(reflinks: &Reflinks) {
    reflinks.unsupported();
}

fn ignore_not_found(cause: std::io::Error) -> std::io::Result<()> {
    if is_not_found(&cause) { Ok(()) } else { Err(cause) }
}

fn sort_stale_directories(paths: &mut [Utf8PathBuf]) {
    paths.sort_by_key(|path| core::cmp::Reverse(path.as_str().len()));
}

fn walk_entry_is_directory(entry: &walkdir::DirEntry) -> bool {
    entry.file_type().is_dir()
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn stale_directory_failure<T>(dir: &Utf8Path, cause: std::io::Error) -> Result<T> {
    Err(error!("could not remove stale directory `{dir}`").caused_by(cause))
}

fn directory_has_expected_children(cause: &std::io::Error) -> bool {
    is_not_empty_error(cause)
}

/// Checks if an IO error indicates the directory is not empty.
fn is_not_empty_error(err: &std::io::Error) -> bool {
    // On Unix, ENOTEMPTY; on Windows, ERROR_DIR_NOT_EMPTY.
    // #[gamma::skip(logical.or_remove_right, reason = "On Linux raw errno 39 is already classified as DirectoryNotEmpty by std, so the explicit Linux-code fallback adds no accepted error.", tag = "equivalent")]
    let not_empty_kind_or_linux_code = err.kind() == ErrorKind::DirectoryNotEmpty || err.raw_os_error() == Some(39);
    not_empty_kind_or_linux_code || err.raw_os_error() == Some(66) // ENOTEMPTY on macOS
}

/// Records the first failure.
fn record(failure: &Mutex<Option<Error>>, cause: Error) {
    if let Ok(mut held) = failure.lock()
        && held.is_none()
    {
        *held = Some(cause);
    }
}

#[cfg(test)]
#[cfg(not(miri))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    #[test]
    fn source_entry_collection_keeps_only_named_unpruned_entries_inside_the_root() {
        let root = Utf8Path::new("workspace");
        let excluded = root.join("scratch");
        let entries = Mutex::new(HashSet::default());
        let failure = Mutex::new(None);
        for (path, expected) in [
            ("outside/file.rs", WalkState::Continue),
            ("workspace", WalkState::Continue),
            ("workspace/scratch", WalkState::Skip),
            ("workspace/src/lib.rs", WalkState::Continue),
        ] {
            assert_eq!(
                collect_source_entry(std::path::Path::new(path), root, &excluded, &entries, &failure),
                expected
            );
        }
        assert_eq!(entries.into_inner().unwrap(), HashSet::from_iter([Utf8PathBuf::from("src/lib.rs")]));
        assert!(failure.into_inner().unwrap().is_none());
    }

    #[test]
    fn an_unrepresentable_walk_entry_stops_collection_and_preserves_the_path_error() {
        #[cfg(windows)]
        let invalid = std::ffi::OsString::from_wide(&[0xd800]);
        #[cfg(unix)]
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        let path = std::path::PathBuf::from(invalid);
        let entries = Mutex::new(HashSet::default());
        let failure = Mutex::new(None);
        assert_eq!(
            collect_source_entry(&path, Utf8Path::new("workspace"), Utf8Path::new("scratch"), &entries, &failure),
            WalkState::Quit
        );
        assert_eq!(entries.into_inner().unwrap(), HashSet::default());
        assert_eq!(
            failure.into_inner().unwrap().unwrap().message(),
            format!("`{}` is not valid UTF-8 and cannot be synchronized", path.display())
        );
    }

    #[test]
    fn ordered_sync_stops_at_the_first_io_refusal_and_stale_directory_errors_are_not_silenced() {
        let entries = ["b", "a"].map(Utf8PathBuf::from);
        let mut visited = Vec::new();
        let failure = sync_entries_in_order(&entries, |path| {
            visited.push(path.to_owned());
            Err(error!("owned sync refusal"))
        })
        .unwrap_err();
        assert_eq!(failure.message(), "owned sync refusal");
        assert_eq!(visited, [Utf8PathBuf::from("a")]);

        let root = Utf8Path::new("scratch");
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other] {
            let failure = remove_stale_with(
                root,
                &HashSet::<Utf8PathBuf>::new(),
                [Ok((root.join("stale").into_std_path_buf(), true))],
                |_| panic!("there is no stale file"),
                |_| Err(io::Error::new(kind, "owned directory refusal")),
            )
            .unwrap_err();
            assert!(failure.to_string().contains("owned directory refusal"), "{failure}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn delta_sync_returns_a_locked_destination_error_without_panicking_or_losing_the_file() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let (_directory, from, to) = tree();
        fs::write(from.join("input.rs"), "new").unwrap();
        fs::create_dir_all(&to).unwrap();
        let destination = to.join("input.rs");
        fs::write(&destination, "old").unwrap();
        let locked = File::options().read(true).share_mode(0).open(&destination).unwrap();
        let failure = delta_sync(&from, &to, &to, CopyOptions::default(), &Reflinks::new()).unwrap_err();
        assert_ne!(failure.message(), "");
        drop(locked);
        assert_eq!(fs::read_to_string(destination).unwrap(), "old");
    }

    #[test]
    fn a_failed_sentinel_invalidation_stops_sync_before_any_copy_or_removal() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap().join("scratch");
        fs::create_dir(&root).unwrap();
        mark_consistent(&root);
        let failure = sync_or_copy_with_sentinel(
            (Utf8Path::new("source"), &root, Utf8Path::new("excluded")),
            CopyOptions::default(),
            |_, _, _, _, _| panic!("the consistency marker must be invalidated before synchronizing"),
            |_| panic!("invalidation refusal cannot trigger destructive fallback"),
            |_, _, _, _, _| panic!("invalidation refusal cannot copy"),
            |path| {
                assert_eq!(path, root);
                Err(error!("sentinel removal refused"))
            },
        )
        .unwrap_err();
        assert_eq!(failure.message(), "sentinel removal refused");
        assert!(is_consistent(&root));
    }

    #[test]
    fn source_collection_excludes_the_native_walk_root() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let root = Utf8Path::from_path(directory.path()).unwrap();
        fs::write(root.join("lib.rs"), "").unwrap();
        let entries = collect_source_entries(root, &root.join("excluded"), CopyOptions::default()).unwrap();
        assert_eq!(entries, HashSet::from([Utf8PathBuf::from("lib.rs")]));
    }

    #[test]
    fn file_sync_propagates_inspection_comparison_removal_and_copy_failures() {
        let destination = Utf8Path::new("scratch-file");
        let failure = sync_file_with::<()>(
            destination,
            || Err(io::Error::from(ErrorKind::PermissionDenied)),
            |()| panic!("inspection did not authorize comparison"),
            |_| panic!("inspection did not authorize removal"),
            || panic!("inspection did not authorize copying"),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("could not inspect"));
        for directory in [false, true] {
            let failure = sync_file_with::<()>(
                destination,
                || {
                    Ok(if directory {
                        FileDestination::Directory
                    } else {
                        FileDestination::Link
                    })
                },
                |()| panic!("a type mismatch is not a regular file"),
                |actual| {
                    assert_eq!(actual, directory);
                    Err(io::Error::other("removal refused"))
                },
                || panic!("failed removal must not be followed by copying"),
            )
            .unwrap_err();
            assert!(failure.to_string().contains(if directory {
                "could not remove stale directory"
            } else {
                "could not remove stale entry"
            }));
        }
        let failure = sync_file_with(
            destination,
            || Ok(FileDestination::File(())),
            |()| Err(error!("comparison refused")),
            |_| panic!(),
            || panic!(),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "comparison refused");
        for missing in [false, true] {
            let failure = sync_file_with(
                destination,
                || {
                    if missing {
                        Err(io::Error::from(ErrorKind::NotFound))
                    } else {
                        Ok(FileDestination::File(()))
                    }
                },
                |()| Ok(true),
                |_| panic!("regular or absent entries need no type-mismatch removal"),
                || Err(error!("copy refused")),
            )
            .unwrap_err();
            assert_eq!(failure.message(), "copy refused");
        }
        sync_file_with(
            destination,
            || Ok(FileDestination::File(())),
            |()| Ok(false),
            |_| panic!(),
            || panic!("unchanged bytes retain their mtime"),
        )
        .unwrap();
    }

    #[test]
    fn link_sync_removes_stale_files_and_directories_before_recreating_the_link() {
        let destination = Utf8Path::new("scratch-link");
        for (previous, expected_directory, kind) in [
            (FileDestination::File(()), false, "entry"),
            (FileDestination::Directory, true, "directory"),
        ] {
            let failure = sync_link(
                destination,
                || Ok("target".into()),
                || Ok(previous),
                || panic!("ordinary entries have no symlink target"),
                |directory| {
                    assert_eq!(directory, expected_directory);
                    Err(io::Error::new(ErrorKind::PermissionDenied, "owned removal refusal"))
                },
                |_| panic!("failed removal must not create a replacement"),
            )
            .unwrap_err();
            let cause = std::error::Error::source(&failure).unwrap().downcast_ref::<io::Error>().unwrap();
            assert_eq!(cause.kind(), ErrorKind::PermissionDenied);
            assert_eq!(cause.to_string(), "owned removal refusal");
            assert_eq!(
                failure.to_string(),
                format!("could not remove stale {kind} at `scratch-link`: owned removal refusal")
            );
        }
    }

    #[test]
    fn link_sync_injects_read_metadata_and_removal_failures_without_touching_storage() {
        let destination = Utf8Path::new("scratch-link");
        let failure = sync_link(
            destination,
            || Err(error!("source link refused")),
            || panic!(),
            || panic!(),
            |_| panic!(),
            |_| panic!(),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "source link refused");
        let failure = sync_link(
            destination,
            || Ok("target".into()),
            || Err(io::Error::from(ErrorKind::PermissionDenied)),
            || panic!(),
            |_| panic!(),
            |_| panic!(),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("could not inspect"));
        sync_link(
            destination,
            || Ok("target".into()),
            || Ok(FileDestination::Link),
            || Ok("target".into()),
            |_| panic!("unchanged links are retained"),
            |_| panic!(),
        )
        .unwrap();
        let failure = sync_link(
            destination,
            || Ok("target".into()),
            || Ok(FileDestination::Link),
            || Err(io::Error::from(ErrorKind::PermissionDenied)),
            |directory| {
                assert!(!directory, "directory links use link removal, not recursive directory removal");
                Err(io::Error::other("removal refused"))
            },
            |_| panic!("failed removal must not create a replacement"),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("could not remove stale entry"));
        let failure = sync_link(
            destination,
            || Ok("target".into()),
            || Err(io::Error::from(ErrorKind::NotFound)),
            || panic!(),
            |_| panic!(),
            |target| {
                assert_eq!(target, std::path::Path::new("target"));
                Err(error!("link creation refused"))
            },
        )
        .unwrap_err();
        assert_eq!(failure.message(), "link creation refused");
    }

    #[test]
    fn stale_walk_and_file_removal_failures_stop_delta_cleanup() {
        let root = Utf8Path::new("scratch");
        let expected = HashSet::<Utf8PathBuf>::new();
        let entries = [Ok((root.join("stale").into_std_path_buf(), false)), Err(error!("walk refused"))];
        let failure = remove_stale_with(
            root,
            &expected,
            entries,
            |_| panic!("an incomplete walk cannot remove entries"),
            |_| panic!(),
        )
        .unwrap_err();
        assert_eq!(failure.message(), "walk refused");
        let failure = remove_stale_with(
            root,
            &expected,
            [Ok((root.join("stale").into_std_path_buf(), false))],
            |_| Err(io::Error::from(ErrorKind::PermissionDenied)),
            |_| panic!("failed file removal must not advance to directory cleanup"),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("could not remove stale file"));
    }

    #[test]
    fn a_case_only_source_rename_keeps_the_new_spelling_and_contents_in_the_scratch_tree() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let base = Utf8Path::from_path(directory.path()).unwrap();
        let source = base.join("source");
        let scratch = base.join("scratch");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("Foo.rs"), "unchanged bytes").unwrap();
        let skip = base.join("excluded");
        assert_eq!(
            sync_or_copy(&source, &scratch, &skip, CopyOptions::default()).unwrap(),
            SyncOutcome::FreshCopy
        );
        fs::rename(source.join("Foo.rs"), source.join("foo.rs")).unwrap();
        assert_eq!(
            sync_or_copy(&source, &scratch, &skip, CopyOptions::default()).unwrap(),
            SyncOutcome::Synchronized
        );
        assert_eq!(fs::read_to_string(scratch.join("foo.rs")).unwrap(), "unchanged bytes");
        assert_eq!(fs::read_dir(scratch).unwrap().next().unwrap().unwrap().file_name(), "foo.rs");
    }

    #[test]
    #[cfg(windows)]
    fn stale_and_type_changed_windows_directory_links_do_not_force_a_fresh_copy() {
        for type_changed in [false, true] {
            let directory = tempfile::tempdir_in(".").unwrap();
            let base = Utf8Path::from_path(directory.path()).unwrap().canonicalize_utf8().unwrap();
            let source = base.join("source");
            let scratch = base.join("scratch");
            let target = base.join("outside");
            fs::create_dir(&source).unwrap();
            fs::create_dir(&scratch).unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("keep"), "outside bytes").unwrap();
            if let Err(cause) = std::os::windows::fs::symlink_dir(&target, scratch.join("entry")) {
                assert_eq!(
                    cause.kind(),
                    ErrorKind::PermissionDenied,
                    "only lack of native link privilege may skip this case"
                );
                return;
            }
            if type_changed {
                fs::write(source.join("entry"), "replacement file").unwrap();
            }
            mark_consistent(&scratch);
            assert_eq!(
                sync_or_copy(&source, &scratch, &base.join("excluded"), CopyOptions::default()).unwrap(),
                SyncOutcome::Synchronized
            );
            assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "outside bytes");
            if type_changed {
                assert_eq!(fs::read_to_string(scratch.join("entry")).unwrap(), "replacement file");
            } else {
                assert!(!scratch.join("entry").exists());
            }
        }
    }

    #[test]
    fn oct25_delta_sync_orders_parents_before_children_and_equal_depths_lexically() {
        let entries = ["z/child/leaf.rs", "z/child", "a/file.rs", "z", "a"].map(Utf8PathBuf::from);
        let mut visited = Vec::new();
        sync_entries_in_order(&entries, |path| {
            visited.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            visited,
            ["a", "z", "a/file.rs", "z/child", "z/child/leaf.rs"].map(Utf8PathBuf::from)
        );
    }

    #[test]
    fn oct25_stale_inventory_continues_after_an_outside_root_entry() {
        let root = Utf8Path::new("workspace");
        let (files, directories) = stale_inventory(
            root,
            &HashSet::<Utf8PathBuf>::default(),
            [
                ("outside/ignored.rs".into(), false),
                ("workspace/stale.rs".into(), false),
                ("workspace/old".into(), true),
            ]
            .map(Ok),
        )
        .unwrap();
        assert_eq!(files, [Utf8PathBuf::from("workspace/stale.rs")]);
        assert_eq!(directories, [Utf8PathBuf::from("workspace/old")]);
    }

    #[test]
    fn recovered_non_utf8_stale_entry_does_not_hide_later_files_or_directories() {
        #[cfg(windows)]
        let invalid = std::ffi::OsString::from_wide(&[0xd800]);
        #[cfg(unix)]
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        let root = Utf8Path::new("scratch");
        let file = root.join("later.rs");
        let directory = root.join("later-directory");
        let expected = HashSet::from([Utf8PathBuf::from("kept")]);
        let entries = [
            (root.as_std_path().to_owned(), true),
            (root.join("kept").into_std_path_buf(), false),
            (root.as_std_path().join(invalid), false),
            (file.clone().into_std_path_buf(), false),
            (directory.clone().into_std_path_buf(), true),
        ];
        assert_eq!(
            stale_inventory(root, &expected, entries.map(Ok)).unwrap(),
            (vec![file], vec![directory])
        );
    }

    #[test]
    fn directory_sync_preserves_inspection_failures() {
        let destination = Utf8Path::new("in-memory-sync-directory");
        let inspection = sync_directory_with(
            destination,
            || Err(ErrorKind::PermissionDenied.into()),
            |_| panic!("an inspection failure must not remove anything"),
            |_| panic!("an inspection failure must not create anything"),
        )
        .unwrap_err();
        assert_eq!(inspection.message(), "could not inspect `in-memory-sync-directory`");
    }

    #[test]
    fn directory_sync_preserves_removal_failures() {
        let destination = Utf8Path::new("in-memory-sync-directory");
        let removal = sync_directory_with(
            destination,
            || Ok(false),
            |actual| {
                assert_eq!(actual, destination);
                Err(ErrorKind::PermissionDenied.into())
            },
            |_| panic!("a removal failure must not create anything"),
        )
        .unwrap_err();
        assert_eq!(removal.message(), "could not remove stale entry at `in-memory-sync-directory`");
    }

    #[test]
    fn recovered_directory_sync_preserves_an_existing_directory_and_returns_creation_errors() {
        let destination = Utf8Path::new("in-memory-sync-directory");
        sync_directory_with(
            destination,
            || Ok(true),
            |_| panic!("an existing directory must not be removed"),
            |_| panic!("an existing directory must not be created again"),
        )
        .unwrap();
        let mut creations = 0;
        let failure = sync_directory_with(
            destination,
            || Err(std::io::ErrorKind::NotFound.into()),
            |_| panic!("a missing directory must not be removed"),
            |actual| {
                assert_eq!(actual, destination);
                creations += 1;
                Err(std::io::Error::new(ErrorKind::PermissionDenied, "named directory-creation refusal"))
            },
        )
        .unwrap_err();
        assert_eq!(failure.message(), "could not create `in-memory-sync-directory`");
        assert_eq!(creations, 1);
    }

    #[test]
    fn recovered_clearing_an_absent_sentinel_is_success_but_other_removal_errors_are_returned() {
        let root = Utf8Path::new("never-written-sentinel-root");
        for (kind, succeeds) in [(ErrorKind::NotFound, true), (ErrorKind::PermissionDenied, false)] {
            let result = clear_sentinel_with(root, |path| {
                assert_eq!(path, sentinel(root));
                Err(std::io::Error::new(kind, "in-memory sentinel removal"))
            });
            if succeeds {
                result.unwrap();
            } else {
                let failure = result.unwrap_err();
                assert_eq!(
                    failure.message(),
                    format!(
                        "could not invalidate scratch consistency at `{}`; close files held open there and retry",
                        sentinel(root)
                    )
                );
            }
        }
    }

    use core::time::Duration;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt as _;
    use std::process::Command;
    use std::{io, thread};

    use super::*;

    #[test]
    fn non_utf8_source_paths_stop_collection_instead_of_disappearing() {
        #[cfg(windows)]
        let name = std::ffi::OsString::from_wide(&[0xd800]);
        #[cfg(unix)]
        let name = std::ffi::OsString::from_vec(vec![0xff]);
        let path = std::path::PathBuf::from(name);
        let failure = Mutex::new(None);
        assert!(source_path(&path, &failure).is_none());
        let failure = failure.into_inner().unwrap().unwrap();
        assert_eq!(
            failure.message(),
            format!("`{}` is not valid UTF-8 and cannot be synchronized", path.display())
        );
    }

    #[test]
    fn source_walk_ignores_parent_rules_and_search_only_ignores_but_honors_git_exclude() {
        let mut settings = Vec::new();
        configure_source_walk(CopyOptions::default(), |setting, enabled| settings.push((setting, enabled)));
        for (setting, enabled) in [
            (WalkSetting::Parents, false),
            (WalkSetting::Ignore, false),
            (WalkSetting::GitExclude, true),
            (WalkSetting::RequireGit, true),
        ] {
            assert_eq!(
                settings
                    .iter()
                    .filter(|(observed, _)| *observed == setting)
                    .copied()
                    .collect::<Vec<_>>(),
                [(setting, enabled)]
            );
        }
    }

    #[test]
    fn tracked_overrides_restore_ignored_inputs_but_never_deleted_or_pruned_files() {
        let source = Utf8Path::new("source");
        let mut result = HashSet::from([Utf8PathBuf::from(".gitignore")]);
        let mut inspected = Vec::new();
        restore_tracked_entries(
            &mut result,
            source,
            &source.join("scratch"),
            ["forced", "deleted", "target/tracked", "scratch/tracked"]
                .map(Utf8PathBuf::from)
                .to_vec(),
            |path| {
                inspected.push(path.to_owned());
                path == source.join("forced")
            },
        );
        assert_eq!(inspected, [source.join("forced"), source.join("deleted")]);
        assert_eq!(
            result,
            HashSet::from([Utf8PathBuf::from(".gitignore"), Utf8PathBuf::from("forced")])
        );
    }

    #[test]
    fn source_walk_disables_global_git_excludes_without_disabling_workspace_ignore_policy() {
        for copy_ignored in [false, true] {
            let mut settings = Vec::new();
            configure_source_walk(CopyOptions { copy_ignored }, |setting, enabled| settings.push((setting, enabled)));
            assert_eq!(
                settings,
                [
                    (WalkSetting::Hidden, false),
                    (WalkSetting::Parents, false),
                    (WalkSetting::RequireGit, true),
                    (WalkSetting::GitIgnore, !copy_ignored),
                    (WalkSetting::GitExclude, !copy_ignored),
                    (WalkSetting::GitGlobal, false),
                    (WalkSetting::Ignore, false),
                    (WalkSetting::FollowLinks, false),
                ]
            );
        }
    }

    #[test]
    fn clone_support_failure_is_shared_only_within_its_operation() {
        let operation = Reflinks::new();
        let shared = operation.clone();
        assert_eq!(should_try_reflink(&operation), !cfg!(target_env = "musl"));
        mark_reflinks_unsupported(&operation);
        assert!(!should_try_reflink(&operation));
        assert!(!should_try_reflink(&shared));
        assert_eq!(should_try_reflink(&Reflinks::new()), !cfg!(target_env = "musl"));
    }

    #[test]
    fn independent_reader_failures_propagate_and_short_reads_are_aligned() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(ErrorKind::PermissionDenied, "scripted reader failure"))
            }
        }
        struct Chunked<'a>(&'a [u8], usize);
        impl Read for Chunked<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let length = buf.len().min(self.0.len()).min(self.1);
                buf[..length].copy_from_slice(&self.0[..length]);
                self.0 = &self.0[length..];
                Ok(length)
            }
        }
        assert_eq!(
            readers_have_same_contents(Broken, io::empty()).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            readers_have_same_contents(io::empty(), Broken).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(readers_have_same_contents(Chunked(b"abcdefg", 1), Chunked(b"abcdefg", 3)).unwrap());
        assert!(!readers_have_same_contents(Chunked(b"abcdefg", 1), Chunked(b"abcXefg", 3)).unwrap());
    }

    #[test]
    fn directory_not_empty_classification_accepts_only_the_portable_and_platform_codes() {
        assert!(is_not_empty_error(&io::Error::from(ErrorKind::DirectoryNotEmpty)));
        for code in [39, 66] {
            assert!(is_not_empty_error(&io::Error::from_raw_os_error(code)), "code {code}");
        }
        for code in [0, 1, 38, 40, 65, 67] {
            assert!(!is_not_empty_error(&io::Error::from_raw_os_error(code)), "code {code}");
        }
        assert!(!is_not_empty_error(&io::Error::other("different failure")));
        assert!(directory_has_expected_children(&io::Error::from(ErrorKind::DirectoryNotEmpty)));
        assert!(!directory_has_expected_children(&io::Error::other("different failure")));
    }

    #[test]
    fn pruning_checks_every_prefix_and_not_only_the_leaf() {
        let root = Utf8Path::new("C:/workspace");
        let excluded = root.join("target");

        assert!(is_pruned_anywhere(root, Utf8Path::new("target/deep/file"), &excluded));
        assert!(!is_pruned_anywhere(root, Utf8Path::new("src/target/file"), &excluded));
        assert!(!is_pruned_anywhere(root, Utf8Path::new("src/lib.rs"), &excluded));
    }

    #[test]
    fn content_comparison_distinguishes_empty_prefix_and_boundary_differences() {
        assert!(readers_have_same_contents(io::Cursor::new([]), io::Cursor::new([])).unwrap());
        assert!(!readers_have_same_contents(io::Cursor::new([]), io::Cursor::new([1])).unwrap());
        assert!(!readers_have_same_contents(io::Cursor::new([1]), io::Cursor::new([])).unwrap());

        let mut left = vec![b'a'; 16 * 1024 + 1];
        let mut right = left.clone();
        right[16 * 1024] = b'b';
        assert!(!readers_have_same_contents(io::Cursor::new(&left), io::Cursor::new(&right)).unwrap());
        left[16 * 1024] = b'b';
        assert!(readers_have_same_contents(io::Cursor::new(&left), io::Cursor::new(&right)).unwrap());
    }

    #[test]
    fn every_successful_sync_path_restores_the_consistency_sentinel() {
        let (_temporary, from, to) = tree();
        let skip = from.join("target");
        fs::write(from.join("file"), "one").expect("source");

        assert_eq!(
            sync_or_copy(&from, &to, &skip, CopyOptions::default()).unwrap(),
            SyncOutcome::FreshCopy
        );
        assert!(is_consistent(&to));

        fs::write(from.join("file"), "two").expect("changed source");
        assert_eq!(
            sync_or_copy(&from, &to, &skip, CopyOptions::default()).unwrap(),
            SyncOutcome::Synchronized
        );
        assert!(is_consistent(&to));
        assert_eq!(fs::read_to_string(to.join("file")).unwrap(), "two");

        clear_sentinel(&to).unwrap();
        assert!(!is_consistent(&to));
        assert_eq!(
            sync_or_copy(&from, &to, &skip, CopyOptions::default()).unwrap(),
            SyncOutcome::FreshCopy
        );
        assert!(is_consistent(&to));
    }

    #[test]
    fn source_collection_obeys_hidden_ignore_pruning_and_link_boundaries() {
        let (_temporary, from, _to) = tree();
        fs::write(from.join(".gitignore"), "ignored.txt\n").expect("ignore");
        fs::write(from.join(".hidden"), "hidden").expect("hidden");
        fs::write(from.join("ignored.txt"), "ignored").expect("ignored");
        fs::create_dir_all(from.join("real")).expect("real directory");
        fs::write(from.join("real/file"), "real").expect("real file");
        let skip = from.join("real");
        let status = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&from)
            .status()
            .expect("git runs");
        assert!(status.success());

        let ignored = collect_source_entries(&from, &skip, CopyOptions::default()).expect("default collection");
        assert!(ignored.contains(Utf8Path::new(".hidden")));
        assert!(!ignored.contains(Utf8Path::new("ignored.txt")));
        assert!(!ignored.iter().any(|path| path.starts_with("real")));

        let included = collect_source_entries(&from, &skip, CopyOptions { copy_ignored: true }).expect("ignored-file collection");
        assert!(included.contains(Utf8Path::new(".hidden")));
        assert!(included.contains(Utf8Path::new("ignored.txt")));
        assert!(!included.iter().any(|path| path.starts_with("real")));
    }

    #[test]
    fn synchronization_predicates_distinguish_every_file_state() {
        let (_temporary, from, to) = tree();
        fs::write(from.join("file"), "abc").expect("source");
        fs::create_dir_all(&to).expect("destination");
        fs::write(to.join("same"), "abc").expect("same");
        fs::write(to.join("longer"), "abcd").expect("longer");
        fs::create_dir_all(to.join("directory")).expect("directory");

        assert!(is_walk_root(Utf8Path::new("")));
        assert!(!is_walk_root(Utf8Path::new("file")));
        assert!(source_entry_exists(&from.join("file")));
        assert!(!source_entry_exists(&from.join("missing")));

        let same = fs::metadata(to.join("same")).unwrap();
        let longer = fs::metadata(to.join("longer")).unwrap();
        let directory = fs::metadata(to.join("directory")).unwrap();
        assert!(!different_lengths(&same, &same));
        assert!(different_lengths(&same, &longer));
        assert!(metadata_is_directory(&directory));
        assert!(!metadata_is_directory(&same));
        assert!(!metadata_is_symlink(&same));
        assert!(is_not_found(&io::Error::from(ErrorKind::NotFound)));
        assert!(!is_not_found(&io::Error::other("other")));
        ignore_not_found(io::Error::from(ErrorKind::NotFound)).unwrap();
        assert!(ignore_not_found(io::Error::other("other")).is_err());

        let mut paths = vec![Utf8PathBuf::from("a"), Utf8PathBuf::from("a/b/c"), Utf8PathBuf::from("a/b")];
        sort_stale_directories(&mut paths);
        assert_eq!(paths, ["a/b/c", "a/b", "a"]);
    }

    struct ScheduledReader<'a> {
        bytes: &'a [u8],
        schedule: &'a [usize],
        offset: usize,
        turn: usize,
    }

    impl Read for ScheduledReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.offset == self.bytes.len() {
                return Ok(0);
            }

            let scheduled = self.schedule[self.turn % self.schedule.len()];
            self.turn += 1;
            let count = scheduled.min(buf.len()).min(self.bytes.len() - self.offset);
            buf[..count].copy_from_slice(&self.bytes[self.offset..self.offset + count]);
            self.offset += count;
            Ok(count)
        }
    }

    fn scheduled_reader<'a>(bytes: &'a [u8], schedule: &'a [usize]) -> ScheduledReader<'a> {
        ScheduledReader {
            bytes,
            schedule,
            offset: 0,
            turn: 0,
        }
    }

    #[test]
    fn content_comparison_aligns_independent_short_reads() {
        let bytes = b"independent short reads must not change equality";

        assert!(readers_have_same_contents(scheduled_reader(bytes, &[1, 7, 2]), scheduled_reader(bytes, &[9, 3])).unwrap());
        assert!(
            !readers_have_same_contents(
                scheduled_reader(bytes, &[1, 7, 2]),
                scheduled_reader(b"independent short reads must not change equalitx", &[9, 3]),
            )
            .unwrap()
        );
        assert!(!readers_have_same_contents(scheduled_reader(bytes, &[8]), scheduled_reader(&bytes[..bytes.len() - 1], &[8])).unwrap());
    }

    fn tree() -> (tempfile::TempDir, Utf8PathBuf, Utf8PathBuf) {
        let temporary = tempfile::tempdir().unwrap();
        let from = Utf8PathBuf::from_path_buf(temporary.path().join("from")).unwrap();
        let to = Utf8PathBuf::from_path_buf(temporary.path().join("to")).unwrap();
        fs::create_dir_all(from.as_std_path()).unwrap();
        (temporary, from, to)
    }

    /// A one-file change in the source is reflected in the scratch tree without recopying
    /// unchanged files.
    #[test]
    fn a_one_file_change_is_synchronized() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        // Initial state: two files.
        fs::write(from.join("a.rs").as_std_path(), "fn a() {}").unwrap();
        fs::write(from.join("b.rs").as_std_path(), "fn b() {}").unwrap();

        let outcome = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(matches!(outcome, SyncOutcome::FreshCopy));
        assert_eq!(fs::read_to_string(to.join("a.rs").as_std_path()).unwrap(), "fn a() {}");

        // Record mtime of b.rs in scratch — it should be preserved.
        let b_mtime_before = fs::metadata(to.join("b.rs").as_std_path()).unwrap().modified().unwrap();

        // Change a.rs in source, leave b.rs unchanged (but update a.rs's mtime).
        thread::sleep(Duration::from_millis(50));
        fs::write(from.join("a.rs").as_std_path(), "fn a_new() {}").unwrap();

        let outcome = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(matches!(outcome, SyncOutcome::Synchronized));
        assert_eq!(fs::read_to_string(to.join("a.rs").as_std_path()).unwrap(), "fn a_new() {}");

        // b.rs should be unchanged — same mtime.
        let b_mtime_after = fs::metadata(to.join("b.rs").as_std_path()).unwrap().modified().unwrap();
        assert_eq!(b_mtime_before, b_mtime_after);
    }

    /// Deleted files are removed from the scratch tree.
    #[test]
    fn a_deletion_is_reflected_in_the_scratch_tree() {
        let (_tmp, from, to) = tree();
        let skip = to.parent().unwrap();

        fs::write(from.join("keep.rs").as_std_path(), "keep").unwrap();
        fs::write(from.join("gone.rs").as_std_path(), "gone").unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(to.join("gone.rs").as_std_path().exists());

        // Delete gone.rs from source.
        fs::remove_file(from.join("gone.rs").as_std_path()).unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(!to.join("gone.rs").as_std_path().exists());
        assert!(to.join("keep.rs").as_std_path().exists());
    }

    /// A renamed file shows up as a deletion + creation.
    #[test]
    fn a_rename_is_reflected_as_deletion_and_creation() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("old.rs").as_std_path(), "fn f() {}").unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(to.join("old.rs").as_std_path().exists());

        // Rename: delete old, create new.
        fs::remove_file(from.join("old.rs").as_std_path()).unwrap();
        fs::write(from.join("new.rs").as_std_path(), "fn f() {}").unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(!to.join("old.rs").as_std_path().exists());
        assert!(to.join("new.rs").as_std_path().exists());
    }

    /// An unchanged tree does not modify any file in the scratch tree.
    #[test]
    fn an_unchanged_tree_leaves_the_scratch_tree_untouched() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("stable.rs").as_std_path(), "fn stable() {}").unwrap();
        fs::create_dir_all(from.join("sub").as_std_path()).unwrap();
        fs::write(from.join("sub/mod.rs").as_std_path(), "mod sub;").unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();

        let mtime_before = fs::metadata(to.join("stable.rs").as_std_path()).unwrap().modified().unwrap();

        // Sync again with no changes.
        thread::sleep(Duration::from_millis(50));
        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();

        let mtime_after = fs::metadata(to.join("stable.rs").as_std_path()).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after);
    }

    /// Symlinks are synchronized correctly.
    #[cfg(unix)]
    #[test]
    fn symlinks_are_synchronized() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("target.txt").as_std_path(), "real").unwrap();
        std::os::unix::fs::symlink("target.txt", from.join("link").as_std_path()).unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(fs::symlink_metadata(to.join("link").as_std_path()).unwrap().is_symlink());
        assert!(metadata_is_symlink(&fs::symlink_metadata(to.join("link")).unwrap()));
        assert!(!link_target_differs(&to.join("link"), std::path::Path::new("target.txt")));
        assert!(link_target_differs(&to.join("link"), std::path::Path::new("different.txt")));
        assert_eq!(
            fs::read_link(to.join("link").as_std_path()).unwrap().to_str().unwrap(),
            "target.txt"
        );

        // Change the link target.
        fs::remove_file(from.join("link").as_std_path()).unwrap();
        std::os::unix::fs::symlink("other.txt", from.join("link").as_std_path()).unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert_eq!(fs::read_link(to.join("link").as_std_path()).unwrap().to_str().unwrap(), "other.txt");
    }

    #[cfg(windows)]
    #[test]
    fn symlinks_are_synchronized() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new(r"C:\nowhere");
        fs::write(from.join("target.txt"), "real").expect("first target");
        fs::write(from.join("other.txt"), "other").expect("second target");
        std::os::windows::fs::symlink_file("target.txt", from.join("link")).expect("source link");

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).expect("initial copy");
        assert!(metadata_is_symlink(&fs::symlink_metadata(to.join("link")).unwrap()));
        assert!(!link_target_differs(&to.join("link"), std::path::Path::new("target.txt")));
        assert!(link_target_differs(&to.join("link"), std::path::Path::new("different.txt")));
        assert_eq!(
            fs::read_link(to.join("link")).expect("copied link"),
            std::path::PathBuf::from("target.txt")
        );

        fs::remove_file(from.join("link")).expect("old source link");
        std::os::windows::fs::symlink_file("other.txt", from.join("link")).expect("changed source link");
        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).expect("changed copy");

        assert_eq!(
            fs::read_link(to.join("link")).expect("updated link"),
            std::path::PathBuf::from("other.txt")
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_sync_replaces_a_file_symlink_without_overwriting_its_target() {
        let (_directory, from, to) = tree();
        fs::create_dir_all(&to).unwrap();
        let source = from.join("input.rs");
        let target = from.join("external.rs");
        let destination = to.join("input.rs");
        fs::write(&source, "new source contents").unwrap();
        fs::write(&target, "unrelated target contents").unwrap();
        std::os::windows::fs::symlink_file(target.canonicalize().unwrap(), &destination).unwrap();
        assert!(fs::symlink_metadata(&destination).unwrap().is_symlink());

        sync_entry(&source, &destination, &Reflinks::new()).unwrap();

        assert!(fs::symlink_metadata(&destination).unwrap().is_file());
        assert!(!fs::symlink_metadata(&destination).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "new source contents");
        assert_eq!(fs::read_to_string(&target).unwrap(), "unrelated target contents");
    }

    #[cfg(windows)]
    #[test]
    fn symlinks_replace_stale_directories_and_create_missing_parents() {
        let (_tmp, from, to) = tree();
        let source = from.join("link");
        let destination = to.join("nested/link");
        fs::write(from.join("target.txt"), "real").expect("target");
        std::os::windows::fs::symlink_file("target.txt", &source).expect("source link");
        fs::create_dir_all(&destination).expect("stale directory");

        sync_symlink(&source, &destination).expect("replace directory with link");
        assert!(fs::symlink_metadata(&destination).expect("link metadata").is_symlink());

        fs::remove_file(&destination).expect("remove copied link");
        fs::remove_dir(destination.parent().expect("parent")).expect("remove empty parent");
        sync_symlink(&source, &destination).expect("create parent and link");
        assert_eq!(
            fs::read_link(&destination).expect("link target"),
            std::path::PathBuf::from("target.txt")
        );
    }

    /// An interrupted prior sync (no sentinel) triggers a fresh copy.
    #[test]
    fn an_interrupted_prior_sync_triggers_a_fresh_copy() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("a.rs").as_std_path(), "fn a() {}").unwrap();

        // Do an initial sync.
        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();

        // Simulate an interrupted sync by removing the sentinel and leaving extra junk.
        clear_sentinel(&to).unwrap();
        fs::write(to.join("junk.rs").as_std_path(), "stale").unwrap();

        let outcome = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(matches!(outcome, SyncOutcome::FreshCopy));
        // Junk should be gone after fresh copy.
        assert!(!to.join("junk.rs").as_std_path().exists());
        assert!(to.join("a.rs").as_std_path().exists());
    }

    /// Extra files in the scratch tree (from a prior instrumentation or interrupted run) are
    /// removed during delta sync.
    #[test]
    fn extra_scratch_files_are_removed() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("real.rs").as_std_path(), "fn real() {}").unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();

        // Manually add extra files to scratch (simulating prior instrumentation leftovers).
        fs::write(to.join("instrumented.rs").as_std_path(), "stale").unwrap();
        fs::create_dir_all(to.join("ghost").as_std_path()).unwrap();
        fs::write(to.join("ghost/file.rs").as_std_path(), "stale").unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();

        assert!(to.join("real.rs").as_std_path().exists());
        assert!(!to.join("instrumented.rs").as_std_path().exists());
        assert!(!to.join("ghost").as_std_path().exists());
    }

    #[test]
    fn changed_bytes_with_identical_size_and_mtime_are_copied_and_freshened() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("f.rs").as_std_path(), "v1").unwrap();
        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        let prior_scratch_mtime = fs::metadata(to.join("f.rs").as_std_path()).unwrap().modified().unwrap();

        fs::write(from.join("f.rs").as_std_path(), "v2").unwrap();
        File::options()
            .write(true)
            .open(from.join("f.rs").as_std_path())
            .unwrap()
            .set_times(FileTimes::new().set_modified(prior_scratch_mtime))
            .unwrap();

        let _ = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();

        assert_eq!(fs::read_to_string(to.join("f.rs").as_std_path()).unwrap(), "v2");
        let dst_mtime = fs::metadata(to.join("f.rs").as_std_path()).unwrap().modified().unwrap();
        assert!(dst_mtime >= prior_scratch_mtime, "changed input must not look older to Cargo");
    }

    /// Sentinel presence/absence controls whether delta sync or fresh copy is chosen.
    #[test]
    fn sentinel_controls_sync_vs_fresh_copy() {
        let (_tmp, from, to) = tree();
        let skip = Utf8Path::new("/nowhere");

        fs::write(from.join("f.rs").as_std_path(), "fn f() {}").unwrap();

        // First call: no existing tree → fresh copy.
        let outcome = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(matches!(outcome, SyncOutcome::FreshCopy));
        assert!(is_consistent(&to));

        // Second call: consistent tree → delta sync.
        let outcome = sync_or_copy(&from, &to, skip, CopyOptions::default()).unwrap();
        assert!(matches!(outcome, SyncOutcome::Synchronized));
    }

    #[test]
    fn directories_are_created_and_replace_stale_files() {
        let (_tmp, from, to) = tree();
        let source_directory = from.join("nested");
        let destination = to.join("nested");
        fs::create_dir_all(&source_directory).expect("source directory");
        fs::create_dir_all(&to).expect("destination root");

        sync_entry(&source_directory, &destination, &Reflinks::new()).expect("new directory");
        assert!(destination.is_dir());

        fs::remove_dir(&destination).expect("empty destination directory");
        fs::write(&destination, "stale file").expect("stale file");
        sync_entry(&source_directory, &destination, &Reflinks::new()).expect("replace stale file");
        assert!(destination.is_dir());
    }

    #[test]
    fn directories_replace_symlinks_without_writing_through_them() {
        let (temporary, from, to) = tree();
        let skip = from.join("target");
        let source_directory = from.join("nested");
        let source_file = source_directory.join("file");
        let destination = to.join("nested");
        let external = Utf8PathBuf::from_path_buf(temporary.path().join("external")).expect("UTF-8 temporary path");

        fs::create_dir_all(&source_directory).expect("source directory");
        fs::write(&source_file, "source contents").expect("source file");
        sync_or_copy(&from, &to, &skip, CopyOptions::default()).expect("initial copy");

        fs::remove_dir_all(&destination).expect("old destination directory");
        fs::create_dir_all(&external).expect("external link target");
        fs::write(external.join("guard"), "untouched").expect("external guard");
        create_directory_symlink(&external, &destination);

        let outcome = sync_or_copy(&from, &to, &skip, CopyOptions::default()).expect("delta sync");

        assert_eq!(outcome, SyncOutcome::Synchronized);
        let metadata = fs::symlink_metadata(&destination).expect("destination metadata");
        assert!(metadata.is_dir());
        assert!(!metadata.is_symlink());
        assert_eq!(
            fs::read_to_string(destination.join("file")).expect("synchronized file"),
            "source contents"
        );
        assert!(!external.join("file").exists(), "sync must not write through the stale link");
        assert_eq!(fs::read_to_string(external.join("guard")).expect("external guard"), "untouched");
    }

    #[cfg(unix)]
    fn create_directory_symlink(target: &Utf8Path, link: &Utf8Path) {
        std::os::unix::fs::symlink(target, link).expect("directory symlink");
    }

    #[cfg(windows)]
    fn create_directory_symlink(target: &Utf8Path, link: &Utf8Path) {
        std::os::windows::fs::symlink_dir(target, link).expect("directory symlink");
    }

    #[test]
    fn regular_files_replace_directories_and_create_missing_parents() {
        let (_tmp, from, to) = tree();
        let source = from.join("file");
        let destination = to.join("deep/file");
        fs::write(&source, "new contents").expect("source file");
        fs::create_dir_all(&destination).expect("stale directory");

        sync_entry(&source, &destination, &Reflinks::new()).expect("replace stale directory");

        assert_eq!(fs::read_to_string(&destination).expect("copied file"), "new contents");
        assert!(destination.parent().expect("parent").is_dir());
    }

    #[test]
    fn permission_changes_make_otherwise_identical_files_differ() {
        let (_tmp, from, to) = tree();
        let source = from.join("file");
        let destination = to.join("file");
        fs::create_dir_all(&to).expect("destination");
        fs::write(&source, "same").expect("source");
        fs::write(&destination, "same").expect("destination");

        let mut permissions = fs::metadata(&source).expect("source metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).expect("readonly source");

        let differs = file_differs(
            &source,
            &destination,
            &fs::metadata(&source).expect("source metadata"),
            &fs::metadata(&destination).expect("destination metadata"),
        )
        .expect("comparison");

        assert!(differs);
    }

    #[test]
    fn content_comparison_reports_open_failures() {
        let (_tmp, from, _to) = tree();
        let existing = from.join("existing");
        let missing = from.join("missing");
        fs::write(&existing, "contents").expect("existing file");

        let left = same_contents(&missing, &existing).expect_err("missing left file");
        assert!(left.to_string().contains("could not read"), "{left}");

        let right = same_contents(&existing, &missing).expect_err("missing right file");
        assert!(right.to_string().contains("could not read"), "{right}");
    }

    #[test]
    fn stale_nonempty_directories_are_retained_for_expected_children() {
        let (_tmp, _from, to) = tree();
        let child = Utf8PathBuf::from("parent/kept");
        fs::create_dir_all(to.join("parent")).expect("parent");
        fs::write(to.join(&child), "kept").expect("expected child");
        let expected = HashSet::from([child.clone()]);

        remove_stale(&to, &expected).expect("stale removal");

        assert_eq!(fs::read_to_string(to.join(child)).expect("expected child remains"), "kept");
        assert!(to.join("parent").is_dir());
    }

    #[test]
    fn only_the_first_parallel_walk_failure_is_recorded() {
        let failure = Mutex::new(None);
        record(&failure, error!("first"));
        record(&failure, error!("second"));

        let recorded = failure.into_inner().expect("unpoisoned").expect("failure");
        assert_eq!(recorded.to_string(), "first");
    }

    #[test]
    fn tracked_ignored_files_are_included_but_pruned_paths_are_not() {
        let (_tmp, from, to) = tree();
        fs::write(from.join(".gitignore"), "ignored.txt\nexcluded/\n").expect("ignore file");
        fs::write(from.join("ignored.txt"), "tracked despite ignore").expect("tracked file");
        fs::create_dir_all(from.join("excluded")).expect("excluded directory");
        fs::write(from.join("excluded/file"), "skip").expect("excluded file");

        let status = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&from)
            .status()
            .expect("git runs");
        assert!(status.success());
        let status = Command::new("git")
            .args(["add", "--force", "ignored.txt"])
            .current_dir(&from)
            .status()
            .expect("git add runs");
        assert!(status.success());

        let entries = collect_source_entries(&from, &from.join("excluded"), CopyOptions::default()).expect("source entries");

        assert!(entries.contains(Utf8Path::new("ignored.txt")));
        assert!(!entries.iter().any(|path| path.starts_with("excluded")));
        assert!(!to.exists(), "collection does not write the destination");
    }
}

#[cfg(any(test, feature = "internals"))]
#[doc(hidden)]
pub mod native_test_util;

#[cfg(all(test, windows))]
#[doc(hidden)]
pub(super) use native_test_util::junction_for_test;
