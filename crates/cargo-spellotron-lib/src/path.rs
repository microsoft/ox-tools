// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};

/// `path` made absolute against the absolute directory `working`, with `.` and `..` resolved
/// lexically, or `None` if a `..` would climb above the file-system root.
///
/// A path typed on the command line is relative to the directory the tool was run from, but every
/// root-relative consumer — globs, overrides, baselines, report locations — keys files by their
/// absolute path, so a spelling such as `./docs/a.md` has to become the same key as the one a walk
/// of the project root produces.
#[must_use]
pub(crate) fn absolute(working: &Utf8Path, path: &Utf8Path) -> Option<Utf8PathBuf> {
    normalize(&working.join(path))
}

/// `path` with `.` dropped and each `..` removing the component before it, or `None` if a `..`
/// has nothing left to remove.
#[must_use]
pub(crate) fn normalize(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut normalized = Utf8PathBuf::new();

    for component in path.components() {
        match component {
            Utf8Component::RootDir => normalized.push(std::path::MAIN_SEPARATOR_STR),
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Utf8Component::Prefix(_) | Utf8Component::Normal(_) => normalized.push(component.as_str()),
        }
    }

    Some(normalized)
}

/// Renders a repository path with the separators used by portable text formats.
#[must_use]
#[cfg(not(windows))]
pub(crate) fn portable(path: &Utf8Path) -> String {
    path.as_str().to_owned()
}

#[must_use]
#[cfg(windows)]
pub(crate) fn portable(path: &Utf8Path) -> String {
    let mut rendered = String::new();

    for component in path.components() {
        match component {
            Utf8Component::RootDir => rendered.push('/'),
            Utf8Component::Prefix(prefix) => rendered.push_str(&prefix.as_str().replace('\\', "/")),
            Utf8Component::CurDir | Utf8Component::ParentDir | Utf8Component::Normal(_) => {
                if !rendered.is_empty() && !rendered.ends_with('/') {
                    rendered.push('/');
                }
                rendered.push_str(component.as_str());
            }
        }
    }

    rendered
}

#[cfg(test)]
mod tests {
    use camino::{Utf8Path, Utf8PathBuf};

    use super::{absolute, portable};

    fn working() -> Utf8PathBuf {
        if cfg!(windows) {
            Utf8PathBuf::from(r"C:\work\project")
        } else {
            Utf8PathBuf::from("/work/project")
        }
    }

    #[test]
    fn relative_spellings_of_one_file_become_the_same_absolute_path() {
        let expected = working().join("docs").join("a.md");

        for spelling in [
            "docs/a.md",
            "./docs/a.md",
            "docs/./a.md",
            "docs/../docs/a.md",
            "../project/docs/a.md",
        ] {
            assert_eq!(absolute(&working(), Utf8Path::new(spelling)), Some(expected.clone()), "{spelling}");
        }
        assert_eq!(absolute(&working(), Utf8Path::new(".")), Some(working()));
        assert_eq!(absolute(&working(), Utf8Path::new("")), Some(working()));
    }

    #[test]
    fn an_absolute_path_is_kept_and_one_climbing_above_the_file_system_root_is_refused() {
        let other = working().parent().expect("the fixture has a parent").join("other.md");

        assert_eq!(absolute(&working(), &other), Some(other));
        assert_eq!(
            absolute(&working(), Utf8Path::new("../..")),
            Some(working().ancestors().last().expect("a path is its own ancestor").to_owned())
        );
        assert_eq!(absolute(&working(), Utf8Path::new("../../..")), None);
    }

    #[cfg(windows)]
    #[test]
    fn regression_drive_and_unc_prefixes_are_portable() {
        assert_eq!(portable(Utf8Path::new(r"C:\src\main.rs")), "C:/src/main.rs");
        assert_eq!(portable(Utf8Path::new(r"\\server\share\src")), "//server/share/src");
        assert_eq!(portable(Utf8Path::new(r"\\?\C:\src")), "//?/C:/src");
    }

    #[cfg(windows)]
    #[test]
    fn windows_separators_become_portable() {
        assert_eq!(portable(Utf8Path::new(r"src\nested\main.rs")), "src/nested/main.rs");
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslashes_in_unix_components_are_preserved() {
        let path = Utf8Path::new(r"src/name\with\backslashes.rs");

        assert_eq!(portable(path), path.as_str());
        assert_eq!(Utf8Path::new(&portable(path)), path);
    }
}
