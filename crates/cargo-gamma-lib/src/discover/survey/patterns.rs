// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Match selected files and validate persistent exclusions against standalone scripts.

use std::ffi::OsStr;

use camino::{Utf8Path, Utf8PathBuf};
use walkdir::WalkDir;

use super::SelectArgs;
use crate::discover::glob::Glob;

/// A basename or a leading wildcard can match at any depth.
fn literal_directory(pattern: &str) -> &Utf8Path {
    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Either wildcard ends the literal prefix regardless of separator order.")]
    let prefix = pattern.split(['*', '?']).next().unwrap_or_default();
    Utf8Path::new(prefix.rsplit_once(std::path::is_separator).map_or("", |(dir, _)| dir))
}

pub(super) struct FilePatterns<'args> {
    include: Vec<(&'args str, Glob)>,
    exclude: Vec<(&'args str, Glob)>,
}

impl<'args> FilePatterns<'args> {
    pub(super) fn new(args: &'args SelectArgs) -> Self {
        let compile = |patterns: &'args [String]| patterns.iter().map(|pattern| (pattern.as_str(), Glob::new(pattern))).collect();

        Self {
            include: compile(&args.files),
            exclude: compile(&args.exclude_files),
        }
    }

    /// Validate against the whole workspace even when `--package` narrows the selection.
    pub(super) fn unmatched(&self, walked: &[Utf8PathBuf], root: &Utf8Path, target: &Utf8Path) -> Option<&'args str> {
        let missing = |(_, compiled): &&(&str, Glob)| !walked.iter().any(|path| compiled.matches(path.as_str()));
        if let Some((pattern, _)) = self.include.iter().find(missing) {
            return Some(pattern);
        }
        let mut unmatched: Vec<_> = self.exclude.iter().filter(missing).collect();
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "The fallback walk can only remove entries. An empty list still returns None.")]
        if unmatched.is_empty() {
            return None;
        }
        // A persistent exclusion for a standalone script must also work when a later diff
        // does not mention it. Only look outside the target inventory for unmatched exclusions.
        let prefixes: Vec<_> = unmatched.iter().map(|(pattern, _)| literal_directory(pattern)).collect();
        let entries = WalkDir::new(root).into_iter().filter_entry(|entry| {
            // #[gamma::skip(logical.or_remove_left, tag = "performance-only", reason = "A matching Rust file already has a candidate prefix and cannot itself be the Cargo output directory or .git. The file shortcut avoids rechecking its path.")]
            if !entry.file_type().is_dir() || entry.depth() == 0 {
                return true;
            }
            if entry.path() == target.as_std_path() || entry.file_name() == ".git" {
                return false;
            }
            entry.path().strip_prefix(root).is_ok_and(|dir| {
                prefixes
                    .iter()
                    .any(|prefix| dir.starts_with(prefix) || prefix.as_std_path().starts_with(dir))
            })
        });
        for entry in entries.flatten() {
            if entry.path().extension() == Some(OsStr::new("rs"))
                // #[gamma::skip(logical.or_remove_right, tag = "native-boundary", reason = "The Unix link fixture verifies linked files. Creating a file symlink on Windows requires privileges that the test host cannot assume.")]
                // #[gamma::skip(logical.and_remove_left, tag = "performance-only", reason = "Following metadata for a non-link directory or special file still reports that it is not a regular file.")]
                // #[gamma::skip(logical.and_remove_right, logical.and_to_or, tag = "native-boundary", reason = "The Unix fixture checks broken links and links to directories. A portable Windows file symlink fixture requires host privileges.")]
                && (entry.file_type().is_file() || (entry.file_type().is_symlink() && entry.path().is_file()))
                && let Ok(relative) = entry.path().strip_prefix(root)
                && let Some(path) = relative.to_str()
            {
                unmatched.retain(|(_, compiled)| !compiled.matches(path));
                // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Further retain calls cannot add exclusions back to the empty list.")]
                if unmatched.is_empty() {
                    return None;
                }
            }
        }
        unmatched.first().map(|(pattern, _)| *pattern)
    }

    pub(super) fn excludes(&self, path: &Utf8Path) -> bool {
        self.exclude.iter().any(|(_, compiled)| compiled.matches(path.as_str()))
    }

    pub(super) fn includes(&self, path: &Utf8Path) -> bool {
        let text = path.as_str();

        if self.excludes(path) {
            return false;
        }

        self.include.is_empty() || self.include.iter().any(|(_pattern, compiled)| compiled.matches(text))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fs;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn standalone_script_links_match_only_regular_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let scripts = root.join("scripts");
        fs::create_dir(&scripts).unwrap();
        symlink("tool-source.txt", scripts.join("tool.rs")).unwrap();
        let args = SelectArgs {
            exclude_files: vec!["scripts/tool.rs".into()],
            ..SelectArgs::default()
        };
        let patterns = FilePatterns::new(&args);
        let unmatched = || patterns.unmatched(&[], root, &root.join("target"));
        assert_eq!(unmatched(), Some("scripts/tool.rs"));
        let source = scripts.join("tool-source.txt");
        fs::write(&source, "fn main() {}").unwrap();
        assert_eq!(unmatched(), None);
        fs::remove_file(&source).unwrap();
        fs::create_dir(&source).unwrap();
        assert_eq!(unmatched(), Some("scripts/tool.rs"));
    }

    #[test]
    fn standalone_exclusions_ignore_git_contents_and_non_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().join(".git");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir(root.join("directory.rs")).unwrap();
        fs::write(root.join(".git/hidden.rs"), "").unwrap();
        fs::write(root.join("note.txt"), "").unwrap();
        fs::write(root.join("script.rs"), "").unwrap();

        for pattern in [".git/hidden.rs", "directory.rs", "note.txt"] {
            let args = SelectArgs {
                exclude_files: vec!["script.rs".into(), pattern.into(), "absent.rs".into()],
                ..SelectArgs::default()
            };
            assert_eq!(FilePatterns::new(&args).unmatched(&[], &root, &root.join("target")), Some(pattern));
        }
    }

    #[test]
    fn standalone_exclusions_skip_cargo_output_but_not_unrelated_target_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap();
        for path in ["scripts/target", "build-output"] {
            fs::create_dir_all(root.join(path)).unwrap();
            fs::write(root.join(path).join("report.rs"), "").unwrap();
        }
        let args = SelectArgs {
            exclude_files: vec!["scripts/target/report.rs".into(), "build-output/report.rs".into()],
            ..SelectArgs::default()
        };
        assert_eq!(
            FilePatterns::new(&args).unmatched(&[], root, &root.join("build-output")),
            Some("build-output/report.rs")
        );
    }

    #[test]
    fn standalone_exclusions_match_nested_paths_and_basename_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap();
        fs::create_dir_all(root.join("tools/scripts/sub")).unwrap();
        fs::write(root.join("tools/scripts/sub/run.rs"), "").unwrap();
        for pattern in ["tools/scripts/**/*.rs", "tools/scr?pts/sub/run.rs", "*/scripts/**", "run.rs"] {
            let args = SelectArgs {
                exclude_files: vec![pattern.into(), "tools/absent/*.rs".into()],
                ..SelectArgs::default()
            };
            assert_eq!(
                FilePatterns::new(&args).unmatched(&[], root, &root.join("target")),
                Some("tools/absent/*.rs"),
                "{pattern}"
            );
        }
    }
}
