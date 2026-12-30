// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Trivial filesystem helpers shared across emit/plan paths.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ohno::{AppError, IntoAppError as _, app_err};

/// Read a file's contents to a string, returning `Ok(None)` if the file
/// does not exist. Any other I/O error is propagated as an `AppError`.
///
/// # Errors
///
/// Returns an error if reading the file fails for a reason other than
/// `NotFound` (e.g., permissions, invalid UTF-8).
pub fn read_file_if_present(path: &Path) -> Result<Option<String>, AppError> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err::<Option<String>, _>(e).into_app_err_with(|| format!("failed to read {}", path.display())),
    }
}

/// Resolve a repo-root-relative forward-slash path against the on-disk tree,
/// matching each path segment **ASCII**-case-insensitively and returning the
/// **actual** stored casing.
///
/// The catalog declares canonical paths (e.g. `Justfile`), but adopters may
/// already carry a different casing (`justfile`). Every file anvil touches is
/// therefore resolved to whatever is already on disk: an exact-case match
/// wins, otherwise an ASCII-case-insensitive match returns the real name, and
/// a segment that doesn't exist (a file anvil is about to create) keeps the
/// canonical casing. Returning the real on-disk name — rather than just
/// testing existence of the literal — is what keeps drift tracking correct on
/// case-insensitive filesystems, where the literal `Justfile` would otherwise
/// "exist" even when the file is named `justfile`.
///
/// ASCII case folding is sufficient and deliberate: every catalog path is a
/// fixed ASCII literal (`Justfile`, `Cargo.toml`, `deny.toml`, …), so there is
/// no non-ASCII segment for which Unicode case folding could matter.
/// # Errors
///
/// Returns an error when a segment has multiple case-insensitive matches and
/// no exact match. Choosing either candidate would make ownership depend on
/// filesystem enumeration order.
pub fn resolve_existing_case_insensitive(repo_root: &Path, relpath: &str) -> Result<String, AppError> {
    resolve_case_insensitive_with(repo_root, relpath, find_entry_case_insensitive)
}

pub(crate) fn resolve_case_insensitive_with(
    repo_root: &Path,
    relpath: &str,
    find_entry: impl Fn(&Path, &str) -> Result<Option<String>, AppError>,
) -> Result<String, AppError> {
    let segments: Vec<&str> = relpath.split('/').filter(|s| !s.is_empty()).collect();
    let mut resolved: Vec<String> = Vec::with_capacity(segments.len());

    for (index, segment) in segments.iter().enumerate() {
        let current_dir = repo_root.join(resolved.join("/"));
        if let Some(actual) = find_entry(&current_dir, segment)? {
            resolved.push(actual);
        } else {
            // This segment (and everything below it) isn't on disk yet;
            // keep the canonical casing for the remainder.
            resolved.extend(segments[index..].iter().map(|s| (*s).to_owned()));
            break;
        }
    }

    Ok(resolved.join("/"))
}

/// Find a directory entry of `dir` whose name equals `name`, preferring an
/// exact-case match and falling back to an ASCII-case-insensitive one. Returns
/// the entry's real on-disk name.
fn find_entry_case_insensitive(dir: &Path, name: &str) -> Result<Option<String>, AppError> {
    find_entry_case_insensitive_with(dir, name, directory_entry_names)
}

fn find_entry_case_insensitive_with(
    dir: &Path,
    name: &str,
    entries: impl FnOnce(&Path) -> Result<Option<Vec<String>>, AppError>,
) -> Result<Option<String>, AppError> {
    let Some(names) = entries(dir)? else {
        return Ok(None);
    };
    selected_entry_with_context(select_entry_case_insensitive(names, name), dir, name)
}

fn directory_entry_names(dir: &Path) -> Result<Option<Vec<String>>, AppError> {
    directory_entry_names_with(dir, |path| {
        std::fs::read_dir(path).map(|entries| entries.map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned())))
    })
}

#[derive(Debug)]
pub(crate) struct RepositoryIo<'a> {
    pub root: &'a Path,
    git_output: fn(&mut std::process::Command) -> std::io::Result<std::process::Output>,
}

impl<'a> RepositoryIo<'a> {
    pub(crate) fn new(root: &'a Path) -> Self {
        Self {
            root,
            git_output: std::process::Command::output,
        }
    }
}

impl crate::UpdateIo for RepositoryIo<'_> {
    fn cargo_manifests(&self) -> Result<Vec<PathBuf>, AppError> {
        let output = (self.git_output)(
            std::process::Command::new("git")
                .args([
                    "ls-files",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "-z",
                    "--",
                    "Cargo.toml",
                    ":(glob)**/Cargo.toml",
                ])
                .current_dir(self.root),
        )
        .into_app_err("failed to inventory Cargo manifests with Git")?;
        if !output.status.success() {
            return Err(app_err!(
                "failed to inventory Cargo manifests with Git: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let paths = String::from_utf8(output.stdout).into_app_err("Cargo manifest paths are not UTF-8")?;
        paths
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(|path| {
                crate::plan::contained_path(self.root, path)?;
                Ok(PathBuf::from(path))
            })
            .collect()
    }

    fn read_file(&self, path: &Path) -> Result<Option<String>, AppError> {
        read_file_if_present(&self.root.join(path))
    }

    fn read_directory(&self, path: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
        read_repository_directory(&self.root.join(path))
    }

    fn write_file(&mut self, path: &Path, content: &str) -> Result<(), AppError> {
        write_repository_file_with(
            self.root,
            path,
            content,
            crate::plan::contained_path,
            crate::plan::write_file,
            crate::manifest::save_text,
        )
    }

    fn remove_file(&mut self, path: &Path) -> std::io::Result<()> {
        remove_repository_file_with(self.root, path, crate::plan::contained_path, |destination| {
            std::fs::remove_file(destination)
        })
    }
}

pub(crate) fn read_repository_directory(dir: &Path) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
    read_repository_directory_with(dir, |path| {
        std::fs::read_dir(path).map(|entries| {
            entries.map(|entry| {
                entry.and_then(|entry| {
                    repository_entry_with(
                        entry.file_name(),
                        entry.file_type(),
                        std::fs::FileType::is_dir,
                        std::fs::FileType::is_symlink,
                        // The injected entry policy covers links without requiring symlink privileges.
                        #[cfg_attr(coverage_nightly, coverage(off))]
                        || entry.path().is_dir(),
                    )
                })
            })
        })
    })
}

fn read_repository_directory_with<I: IntoIterator<Item = std::io::Result<crate::RepositoryEntry>>>(
    dir: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<I>,
) -> Result<Option<Vec<crate::RepositoryEntry>>, AppError> {
    let entries = match read(dir) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(error) => return Err::<_, _>(error).into_app_err_with(|| format!("failed to read directory {}", dir.display())),
    };
    entries
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()
        .into_app_err_with(|| format!("failed to enumerate directory {}", dir.display()))
        .map(Some)
}

fn repository_entry_with<T>(
    name: OsString,
    file_type: std::io::Result<T>,
    is_directory: impl FnOnce(&T) -> bool,
    is_symlink: impl FnOnce(&T) -> bool,
    symlink_target_is_directory: impl FnOnce() -> bool,
) -> std::io::Result<crate::RepositoryEntry> {
    let file_type = file_type?;
    Ok(crate::RepositoryEntry::new(
        name,
        is_directory(&file_type) || (is_symlink(&file_type) && symlink_target_is_directory()),
    ))
}

fn write_repository_file_with(
    root: &Path,
    path: &Path,
    content: &str,
    contained: impl FnOnce(&Path, &str) -> Result<PathBuf, AppError>,
    write: impl FnOnce(&Path, &str) -> Result<(), AppError>,
    save_manifest: impl FnOnce(&Path, &str) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let relative = repository_path_string(path)?;
    if path == Path::new(crate::manifest::MANIFEST_FILE_NAME) {
        contained(root, &relative)?;
        return save_manifest(root, content);
    }
    let destination = contained(root, &relative)?;
    write(&destination, content)
}

fn remove_repository_file_with(
    root: &Path,
    path: &Path,
    contained: impl FnOnce(&Path, &str) -> Result<PathBuf, AppError>,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let relative = repository_path_string(path).map_err(std::io::Error::other)?;
    let destination = contained(root, &relative).map_err(std::io::Error::other)?;
    remove(&destination)
}

pub(crate) fn repository_path_string(path: &Path) -> Result<String, AppError> {
    let text = path
        .to_str()
        .ok_or_else(|| app_err!("repository path is not UTF-8: {}", path.display()))?;
    Ok(text.replace(std::path::MAIN_SEPARATOR, "/"))
}

pub(crate) fn resolve_with_io(io: &dyn crate::UpdateIo, root: &Path, path: &str) -> Result<String, AppError> {
    resolve_case_insensitive_with(root, path, |dir, name| {
        find_entry_case_insensitive_with(dir, name, |dir| {
            Ok(io
                .read_directory(dir)?
                .map(|entries| entries.into_iter().map(|entry| entry.name.to_string_lossy().into_owned()).collect()))
        })
    })
}

fn directory_entry_names_with<I: IntoIterator<Item = std::io::Result<String>>>(
    dir: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<I>,
) -> Result<Option<Vec<String>>, AppError> {
    let entries = match read(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err::<Option<Vec<String>>, _>(error).into_app_err_with(|| format!("failed to read directory {}", dir.display()));
        }
    };
    collect_entry_names(entries, dir).map(Some)
}

fn selected_entry_with_context(selected: Result<Option<String>, Vec<String>>, dir: &Path, name: &str) -> Result<Option<String>, AppError> {
    selected.map_err(|matches| {
        app_err!(
            "cannot resolve path segment '{name}' in {} because these entries differ only by ASCII case: {}",
            if dir.as_os_str().is_empty() {
                "the repository root".to_owned()
            } else {
                dir.display().to_string()
            },
            matches.join(", ")
        )
    })
}

fn collect_entry_names(entries: impl IntoIterator<Item = std::io::Result<String>>, dir: &Path) -> Result<Vec<String>, AppError> {
    entries
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .into_app_err_with(|| format!("failed to enumerate directory {}", dir.display()))
}

fn select_entry_case_insensitive(entries: impl IntoIterator<Item = String>, name: &str) -> Result<Option<String>, Vec<String>> {
    let mut case_insensitive = Vec::new();
    for entry_name in entries {
        if entry_name == name {
            return Ok(Some(entry_name));
        }
        if entry_name.eq_ignore_ascii_case(name) {
            case_insensitive.push(entry_name);
        }
    }
    case_insensitive.sort();
    match case_insensitive.len() {
        0 => Ok(None),
        1 => Ok(case_insensitive.pop()),
        _ => Err(case_insensitive),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::cell::Cell;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt as _;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt as _;

    use tempfile::TempDir;

    use super::*;
    use crate::UpdateIo as _;

    #[test]
    fn invalid_native_repository_paths_never_reach_mutation() {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStrExt as _;
        #[cfg(windows)]
        use std::os::windows::ffi::OsStringExt as _;

        #[cfg(unix)]
        let path = Path::new(std::ffi::OsStr::from_bytes(b"invalid-\xff"));
        #[cfg(windows)]
        let native = std::ffi::OsString::from_wide(&[0xD800]);
        #[cfg(windows)]
        let path = Path::new(&native);
        let error = write_repository_file_with(
            Path::new("memory"),
            path,
            "",
            |_, _| panic!("lossy paths must not reach containment checks"),
            |_, _| panic!("lossy paths must not be written"),
            |_, _| panic!("lossy paths must not publish ownership"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("repository path is not UTF-8"));
        let error = remove_repository_file_with(
            Path::new("memory"),
            path,
            |_, _| panic!("lossy paths must not reach containment checks"),
            |_| panic!("lossy paths must not be removed"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
    }

    #[test]
    #[cfg_attr(miri, ignore = "repository containment canonicalizes real filesystem paths")]
    fn git_manifest_inventory_uses_tracked_and_nonignored_nul_delimited_paths() {
        let io = RepositoryIo {
            root: Path::new(env!("CARGO_MANIFEST_DIR")),
            git_output: |command| {
                assert_eq!(command.get_program(), "git");
                assert_eq!(command.get_current_dir(), Some(Path::new(env!("CARGO_MANIFEST_DIR"))));
                assert_eq!(
                    command.get_args().collect::<Vec<_>>(),
                    [
                        "ls-files",
                        "--cached",
                        "--others",
                        "--exclude-standard",
                        "-z",
                        "--",
                        "Cargo.toml",
                        ":(glob)**/Cargo.toml",
                    ]
                );
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: b"Cargo.toml\0\0".to_vec(),
                    stderr: Vec::new(),
                })
            },
        };
        assert_eq!(io.cargo_manifests().unwrap(), [PathBuf::from("Cargo.toml")]);
    }

    #[test]
    fn git_manifest_inventory_preserves_process_and_encoding_failures() {
        let io = RepositoryIo {
            root: Path::new("repository"),
            git_output: |_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "scripted Git absence")),
        };
        let error = io.cargo_manifests().unwrap_err();
        assert_eq!(error.message(), "scripted Git absence");
        assert!(format!("{error:?}").contains("failed to inventory Cargo manifests with Git"));
        assert_eq!(error.find_source::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotFound);
        let io = RepositoryIo {
            root: Path::new("repository"),
            git_output: |_| {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: vec![0xff],
                    stderr: Vec::new(),
                })
            },
        };
        let error = io.cargo_manifests().unwrap_err();
        assert!(format!("{error:?}").contains("Cargo manifest paths are not UTF-8"));
        let source = error.find_source::<std::string::FromUtf8Error>().unwrap().utf8_error();
        assert_eq!(source.valid_up_to(), 0);
        assert_eq!(source.error_len(), Some(1));
        let io = RepositoryIo {
            root: Path::new("repository"),
            git_output: |_| {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1),
                    stdout: Vec::new(),
                    stderr: b"scripted refusal".to_vec(),
                })
            },
        };
        assert_eq!(
            io.cargo_manifests().unwrap_err().message(),
            "failed to inventory Cargo manifests with Git: scripted refusal"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "repository containment canonicalizes real filesystem paths")]
    fn git_manifest_inventory_returns_containment_errors() {
        let io = RepositoryIo {
            root: Path::new(env!("CARGO_MANIFEST_DIR")),
            git_output: |_| {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: b"../Cargo.toml\0".to_vec(),
                    stderr: Vec::new(),
                })
            },
        };
        assert!(io.cargo_manifests().unwrap_err().to_string().contains(".."));
    }

    #[test]
    fn repository_directory_absence_and_empty_listing_are_distinct() {
        let dir = Path::new("repository").join("catalog");
        for kind in [std::io::ErrorKind::NotFound, std::io::ErrorKind::NotADirectory] {
            assert_eq!(
                read_repository_directory_with(&dir, |requested| {
                    assert_eq!(requested, dir);
                    Err::<Vec<std::io::Result<crate::RepositoryEntry>>, _>(kind.into())
                })
                .unwrap(),
                None
            );
        }
        assert_eq!(
            read_repository_directory_with(&dir, |_| Ok(Vec::<std::io::Result<crate::RepositoryEntry>>::new())).unwrap(),
            Some(Vec::new())
        );
        let entries = vec![
            crate::RepositoryEntry::new("second", false),
            crate::RepositoryEntry::new("first", true),
        ];
        assert_eq!(
            read_repository_directory_with(&dir, |_| Ok(entries.iter().cloned().map(Ok))).unwrap(),
            Some(entries)
        );
    }

    #[test]
    fn repository_directory_errors_retain_their_stage_and_cause() {
        let dir = Path::new("repository").join("catalog");
        let failure = || std::io::Error::new(std::io::ErrorKind::PermissionDenied, "scripted directory failure");
        for (result, context) in [
            (
                read_repository_directory_with(&dir, |_| Err::<Vec<std::io::Result<crate::RepositoryEntry>>, _>(failure())),
                "failed to read directory",
            ),
            (
                read_repository_directory_with(&dir, |_| Ok(vec![Err(failure())])),
                "failed to enumerate directory",
            ),
            (
                read_repository_directory_with(&dir, |_| {
                    Ok(vec![repository_entry_with(
                        "denied".into(),
                        Err::<(), _>(failure()),
                        |()| panic!("failed cached metadata must not be classified"),
                        |()| panic!("failed cached metadata must not be classified"),
                        || panic!("failed cached metadata must not trigger a target lookup"),
                    )])
                }),
                "failed to enumerate directory",
            ),
        ] {
            let error = result.expect_err("directory read, entry and metadata errors must propagate");
            let cause = error.find_source::<std::io::Error>().expect("the I/O cause is retained");
            assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(cause.to_string(), "scripted directory failure");
            assert!(error.to_string().contains(&format!("{context} {}", dir.display())), "{error}");
        }
    }

    #[test]
    fn repository_entries_use_cached_types_and_follow_only_symlinks() {
        for (is_directory, is_symlink, target_is_directory, expected) in [
            (true, false, true, true),
            (false, false, false, false),
            (false, true, true, true),
            (false, true, false, false),
        ] {
            let target_lookups = Cell::new(0);
            let entry = repository_entry_with(
                "entry".into(),
                Ok((is_directory, is_symlink)),
                |file_type| file_type.0,
                |file_type| file_type.1,
                || {
                    assert!(is_symlink, "ordinary entries must use cached file types");
                    target_lookups.set(target_lookups.get() + 1);
                    target_is_directory
                },
            )
            .unwrap();
            assert_eq!(entry, crate::RepositoryEntry::new("entry", expected));
            assert_eq!(target_lookups.get(), u32::from(is_symlink));
        }
    }

    #[test]
    fn repository_writes_normalize_paths_and_forward_content() {
        let root = Path::new("repository");
        let destination = root.join("resolved.txt");
        for path in ["folder/nested/file.txt", r"folder\nested\file.txt", r"folder\nested/file.txt"] {
            let expected = if cfg!(windows) { "folder/nested/file.txt" } else { path };
            let phase = Cell::new(0);
            write_repository_file_with(
                root,
                Path::new(path),
                "replacement",
                |requested_root, relative| {
                    assert_eq!(requested_root, root);
                    assert_eq!(relative, expected);
                    phase.set(1);
                    Ok(destination.clone())
                },
                |requested, content| {
                    assert_eq!(phase.get(), 1);
                    assert_eq!(requested, destination);
                    assert_eq!(content, "replacement");
                    phase.set(2);
                    Ok(())
                },
                |_, _| panic!("ordinary writes must not save the manifest"),
            )
            .unwrap();
            assert_eq!(phase.get(), 2);
        }
    }

    #[test]
    fn repository_writes_stop_at_containment_errors_and_propagate_write_errors() {
        let root = Path::new("repository");
        let path = Path::new("outside.txt");
        let error = write_repository_file_with(
            root,
            path,
            "replacement",
            |_, _| Err(app_err!("outside repository")),
            |_, _| panic!("containment failure must prevent writing"),
            |_, _| panic!("ordinary writes must not save the manifest"),
        )
        .unwrap_err();
        assert_eq!(error.message(), "outside repository");

        let error = write_repository_file_with(
            root,
            path,
            "replacement",
            |_, _| Ok(root.join(path)),
            |_, _| Err(app_err!("write denied")),
            |_, _| panic!("ordinary writes must not save the manifest"),
        )
        .unwrap_err();
        assert_eq!(error.message(), "write denied");
    }

    #[test]
    fn repository_manifest_writes_use_the_manifest_writer_and_retain_errors() {
        let root = Path::new("repository");
        for fails in [false, true] {
            let saved = Cell::new(false);
            let contained = Cell::new(false);
            let result = write_repository_file_with(
                root,
                Path::new(crate::manifest::MANIFEST_FILE_NAME),
                "manifest contents",
                |requested_root, relative| {
                    assert_eq!(requested_root, root);
                    assert_eq!(relative, crate::manifest::MANIFEST_FILE_NAME);
                    contained.set(true);
                    Ok(root.join(relative))
                },
                |_, _| panic!("the manifest must not use the ordinary writer"),
                |requested_root, content| {
                    assert!(contained.get(), "containment must be established before manifest publication");
                    assert_eq!(requested_root, root);
                    assert_eq!(content, "manifest contents");
                    saved.set(true);
                    if fails { Err(app_err!("manifest denied")) } else { Ok(()) }
                },
            );
            assert!(saved.get());
            if fails {
                assert_eq!(result.unwrap_err().message(), "manifest denied");
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn repository_manifest_writes_stop_at_containment_errors() {
        let error = write_repository_file_with(
            Path::new("repository"),
            Path::new(crate::manifest::MANIFEST_FILE_NAME),
            "manifest contents",
            |_, relative| {
                assert_eq!(relative, crate::manifest::MANIFEST_FILE_NAME);
                Err(app_err!("manifest escapes repository"))
            },
            |_, _| panic!("the manifest must not use the ordinary writer"),
            |_, _| panic!("containment failure must prevent manifest publication"),
        )
        .unwrap_err();
        assert_eq!(error.message(), "manifest escapes repository");
    }

    #[test]
    fn repository_removals_normalize_paths_and_use_the_contained_destination() {
        let root = Path::new("repository");
        let destination = root.join("resolved.txt");
        for path in ["folder/nested/file.txt", r"folder\nested\file.txt", r"folder\nested/file.txt"] {
            let expected = if cfg!(windows) { "folder/nested/file.txt" } else { path };
            let phase = Cell::new(0);
            remove_repository_file_with(
                root,
                Path::new(path),
                |requested_root, relative| {
                    assert_eq!(requested_root, root);
                    assert_eq!(relative, expected);
                    phase.set(1);
                    Ok(destination.clone())
                },
                |requested| {
                    assert_eq!(phase.get(), 1);
                    assert_eq!(requested, destination);
                    phase.set(2);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(phase.get(), 2);
        }
    }

    #[test]
    fn repository_removals_stop_at_containment_errors_and_propagate_remove_errors() {
        let root = Path::new("repository");
        let path = Path::new("outside.txt");
        let error = remove_repository_file_with(
            root,
            path,
            |_, _| Err(app_err!("outside repository")),
            |_| panic!("containment failure must prevent removal"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(error.to_string(), "outside repository");

        for kind in [std::io::ErrorKind::PermissionDenied, std::io::ErrorKind::NotFound] {
            let error = remove_repository_file_with(root, path, |_, _| Ok(root.join(path)), |_| Err(kind.into())).unwrap_err();
            assert_eq!(error.kind(), kind);
        }
    }

    fn touch(root: &Path, rel: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, "").unwrap();
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn nonexistent_path_keeps_canonical_casing() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(resolve_existing_case_insensitive(tmp.path(), "Justfile").unwrap(), "Justfile");
        assert_eq!(
            resolve_existing_case_insensitive(tmp.path(), "justfiles/anvil/mod.just").unwrap(),
            "justfiles/anvil/mod.just"
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn exact_match_is_returned() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "Justfile");
        assert_eq!(resolve_existing_case_insensitive(tmp.path(), "Justfile").unwrap(), "Justfile");
    }

    #[test]
    fn exact_match_wins_over_an_earlier_case_insensitive_match() {
        let entries = ["justfile".to_owned(), "Justfile".to_owned()];

        assert_eq!(select_entry_case_insensitive(entries, "Justfile"), Ok(Some("Justfile".to_owned())));
    }

    #[test]
    fn case_resolution_propagates_directory_and_entry_enumeration_errors() {
        let dir = Path::new("catalog");
        for (enumerating, context) in [
            (false, "failed to read directory catalog"),
            (true, "failed to enumerate directory catalog"),
        ] {
            let error = find_entry_case_insensitive_with(dir, "Justfile", |path| {
                directory_entry_names_with(path, |requested| {
                    assert_eq!(requested, dir);
                    let failure = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "scripted directory failure");
                    if enumerating { Ok(vec![Err(failure)]) } else { Err(failure) }
                })
            })
            .expect_err("scripted read and enumeration failures must propagate");
            let cause = error.find_source::<std::io::Error>().expect("the I/O cause is retained");
            assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(cause.to_string(), "scripted directory failure");
            assert_eq!(error.message(), "scripted directory failure");
            let rendered = error.to_string();
            assert_eq!(
                rendered.lines().nth(1).unwrap().split(" (at ").next().unwrap(),
                format!("> {context}")
            );
        }
        assert_eq!(
            directory_entry_names_with(dir, |_| Err::<Vec<std::io::Result<String>>, _>(std::io::ErrorKind::NotFound.into())).unwrap(),
            None
        );
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn empty_path_segments_are_ignored() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("justfile"), "").unwrap();
        assert_eq!(resolve_existing_case_insensitive(tmp.path(), "//Justfile").unwrap(), "justfile");
    }

    #[test]
    fn ambiguous_case_insensitive_matches_are_rejected_in_any_order() {
        for entries in [
            ["JUSTFILE".to_owned(), "justfile".to_owned()],
            ["justfile".to_owned(), "JUSTFILE".to_owned()],
        ] {
            assert_eq!(
                select_entry_case_insensitive(entries, "Justfile"),
                Err(vec!["JUSTFILE".to_owned(), "justfile".to_owned()])
            );
        }
    }

    #[test]
    fn ambiguous_case_insensitive_matches_report_path_context() {
        let error = selected_entry_with_context(
            Err(vec!["JUSTFILE".to_owned(), "justfile".to_owned()]),
            Path::new("catalog"),
            "Justfile",
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "cannot resolve path segment 'Justfile' in catalog because these entries differ only by ASCII case: JUSTFILE, justfile"
        );
    }

    #[cfg_attr(miri, ignore = "reads a directory; miri isolation forbids it")]
    #[test]
    fn missing_directory_is_treated_as_no_match() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing-directory");
        assert_eq!(find_entry_case_insensitive(&missing, "Justfile").unwrap(), None);
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn directory_enumeration_errors_are_propagated_with_path_context() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("not-a-directory");
        std::fs::write(&file, "").unwrap();

        let error = find_entry_case_insensitive(&file, "Justfile").unwrap_err();

        assert!(error.to_string().contains("failed to read directory"), "{error}");
        assert!(error.to_string().contains(&file.display().to_string()), "{error}");
    }

    #[test]
    fn directory_entry_errors_are_propagated_with_path_context() {
        let dir = Path::new("catalog");
        let entries = [Err::<String, _>(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "entry denied",
        ))];

        let error = collect_entry_names(entries, dir).unwrap_err();

        assert!(error.to_string().contains("failed to enumerate directory catalog"), "{error}");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn case_insensitive_match_returns_real_name() {
        let tmp = TempDir::new().unwrap();
        touch(tmp.path(), "justfile");
        // Catalog asks for `Justfile`; the real on-disk name is `justfile`.
        assert_eq!(resolve_existing_case_insensitive(tmp.path(), "Justfile").unwrap(), "justfile");
    }

    #[cfg_attr(miri, ignore = "uses filesystem; miri isolation forbids it")]
    #[test]
    fn read_file_if_present_propagates_non_not_found_errors() {
        // A file containing invalid UTF-8 makes `read_to_string` fail with
        // `InvalidData` (not `NotFound`), exercising the error passthrough
        // arm rather than the `Ok(None)` missing-file arm.
        let tmp = TempDir::new().unwrap();
        let bad = tmp.path().join("bad.bin");
        std::fs::write(&bad, [0xFFu8, 0xFE, 0xFF]).unwrap();
        let err = read_file_if_present(&bad).unwrap_err();
        assert!(err.to_string().contains("failed to read"), "{err}");
    }
}
