// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Where a command's configuration comes from, and the directory it is resolved against.

use std::env;

use camino::{Utf8Path, Utf8PathBuf};

use super::cli::CommonArgs;
use crate::config::{self, Layers, RawConfig, Source};
use crate::{Error, path};

/// The directory configuration is resolved against, and the layers found there.
///
/// Every command that reads configuration goes through here, so that `--config`, `--directory`,
/// and `--no-user-config` mean the same thing everywhere. A flag that works on one subcommand and
/// is quietly ignored on another is the kind of inconsistency that makes a tool feel unreliable.
///
/// # Errors
///
/// Fails if a configuration file named on the command line does not exist, or if any file that is
/// found cannot be read or understood.
pub fn layers_for(common: &CommonArgs) -> Result<(Utf8PathBuf, Layers), Error> {
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Only a working directory the operating system cannot report, or one whose name is not UTF-8, makes this fail; tests cannot produce either without changing the process working directory.")]
    let working = working_directory()?;
    layers_with(common, config::user_file, config::manifest_layers, &working)
}

/// Finds the Cargo manifest settings at and above a directory, outermost first.
pub(crate) type ManifestLookup = fn(&Utf8Path) -> Result<Vec<(Utf8PathBuf, RawConfig)>, Error>;

/// The directory the tool was run from, which relative paths on the command line are relative to.
///
/// # Errors
///
/// Fails if the operating system cannot report the working directory, or if its name is not UTF-8.
pub(crate) fn working_directory() -> Result<Utf8PathBuf, Error> {
    directory_from(env::current_dir())
}

/// Resolves the layers and the absolute project root for a run started in `working`.
///
/// The root is absolute whichever flag decided it, so that a file discovery reaches, a path on the
/// command line, and a report destination are all compared as the same kind of path.
pub(super) fn layers_with(
    common: &CommonArgs,
    user_file: fn() -> Option<Utf8PathBuf>,
    manifest_layers: ManifestLookup,
    working: &Utf8Path,
) -> Result<(Utf8PathBuf, Layers), Error> {
    layers_with_project_lookup(common, user_file, manifest_layers, working, config::find_project_file)
}

pub(super) fn layers_with_project_lookup(
    common: &CommonArgs,
    user_file: fn() -> Option<Utf8PathBuf>,
    manifest_layers: ManifestLookup,
    working: &Utf8Path,
    find_project_file: impl FnOnce(&Utf8Path) -> Result<Option<Utf8PathBuf>, Error>,
) -> Result<(Utf8PathBuf, Layers), Error> {
    let directory = match &common.directory {
        Some(directory) => anchored(working, directory)?,
        None => working.to_owned(),
    };

    let mut layers = Layers::new();

    if !common.no_user_config {
        if let Some((source, raw)) = config::user_words_layer() {
            layers.push(source, raw);
        }

        if let Some(path) = user_file() {
            layers.push(Source::User(path.clone()), config::read(&path)?);
        }
    }

    // Settings written in a Cargo manifest sit between the user's opinions and the project's own
    // file, and are found the same way from wherever the tool was invoked.
    for (path, raw) in manifest_layers(&directory)? {
        layers.push(Source::Manifest(path), raw);
    }

    // A file named explicitly is used whether or not the walk upwards would have found it, and its
    // directory becomes the project root. So does the directory of a file the walk upwards found:
    // the globs in `files.include`, `files.exclude`, and an `[[overrides]]` block are written
    // against the project, so anchoring them to the directory the tool happened to be invoked from
    // would make them mean something different in every subdirectory. Only when there is no
    // project file at all — nothing to be relative to — does the working directory stand in.
    let (root, project) = if let Some(path) = &common.config {
        let path = anchored(working, path)?;
        let root = path.parent().map_or_else(|| working.to_owned(), Utf8Path::to_path_buf);

        (root, Some(path))
    } else {
        let found = find_project_file(&directory)?;
        let root = found
            .as_deref()
            .and_then(Utf8Path::parent)
            .map_or_else(|| directory.clone(), Utf8Path::to_path_buf);

        (root, found)
    };

    if let Some(path) = project {
        layers.push(Source::Project(path.clone()), config::read(&path)?);
    }

    Ok((root, layers))
}

/// `path` as an absolute, lexically normalized path, with relative spellings taken from `working`.
///
/// # Errors
///
/// Fails if a `..` in `path` climbs above the file-system root, which names no directory at all.
pub(crate) fn anchored(working: &Utf8Path, path: &Utf8Path) -> Result<Utf8PathBuf, Error> {
    path::absolute(working, path).ok_or_else(|| Error::Io {
        operation: crate::IoOperation::Read,
        path: path.to_owned(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "path escapes its filesystem root"),
    })
}

fn directory_from(directory: std::io::Result<std::path::PathBuf>) -> Result<Utf8PathBuf, Error> {
    let directory = directory.map_err(|source| Error::Io {
        operation: crate::IoOperation::Read,
        path: Utf8PathBuf::from("."),
        source,
    })?;

    Utf8PathBuf::from_path_buf(directory).map_err(|path| Error::Config {
        path: Utf8PathBuf::from("."),
        detail: format!("the working directory {} is not valid UTF-8", path.display()),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use camino::{Utf8Path, Utf8PathBuf};

    use super::{directory_from, layers_for, layers_with};
    use crate::Error;
    use crate::commands::cli::CommonArgs;
    use crate::config::harness::temp;
    use crate::config::{RawConfig, Source};

    #[test]
    fn the_users_own_configuration_file_is_one_of_the_layers() {
        // The user's file applies to every project they work on, so a project without one of its
        // own still has to be configured by it.
        let directory = crate::config::harness::config_directory().join("spellotron");
        fs::create_dir_all(&directory).expect("created");
        fs::write(directory.join("spellotron.toml"), "[options]\nmin-length = 11\n").expect("written");

        let (_project, root) = temp();
        let common = CommonArgs {
            config: None,
            directory: Some(root),
            no_user_config: false,
            color: crate::commands::ColorMode::Auto,
        };

        let (_root, layers) = layers_for(&common).expect("the layers resolve");

        assert!(
            matches!(layers.entries().first(), Some(&(Source::User(_), _))),
            "the user's file is a layer"
        );
        assert_eq!(layers.resolve(None).expect("the settings resolve").config.min_length, 11);
    }

    #[test]
    fn settings_in_a_cargo_manifest_are_one_of_the_layers() {
        // A Rust project has a manifest whether or not it has a `spellotron.toml`, and settings
        // written there have to reach a run started from the command line, not only one whose
        // layers were built by the library.
        let (_project, root) = temp();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"thing\"\n\n[package.metadata.spellotron]\noptions.min-length = 12\n",
        )
        .expect("written");

        let common = CommonArgs {
            config: None,
            directory: Some(root.clone()),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };

        let (_root, layers) = layers_for(&common).expect("the layers resolve");

        let sources: Vec<Source> = layers.entries().iter().map(|(source, _)| source.clone()).collect();

        assert_eq!(sources, [Source::Manifest(root.join("Cargo.toml"))]);
        assert_eq!(layers.resolve(None).expect("the settings resolve").config.min_length, 12);
    }

    #[test]
    fn a_cargo_manifest_that_cannot_be_read_stops_the_layering() {
        let (_project, root) = temp();
        // Not UTF-8, so the manifest exists but cannot be read as text.
        fs::write(root.join("Cargo.toml"), [0x5b, 0x70, 0xff, 0xfe, 0x5d]).expect("written");
        let common = CommonArgs {
            config: None,
            directory: Some(root),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };

        let error = layers_for(&common).expect_err("an unreadable manifest is an error");

        assert!(matches!(error, Error::Io { .. }), "{error}");
        assert!(error.to_string().contains("Cargo.toml"), "{error}");
    }

    #[test]
    fn project_discovery_errors_stop_command_layering() {
        let working = working();
        let common = CommonArgs {
            config: None,
            directory: Some(working.clone()),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };
        let marker = working.join(".git");
        let error = super::layers_with_project_lookup(
            &common,
            || panic!("user configuration is disabled"),
            no_manifests,
            &working,
            |directory| {
                assert_eq!(directory, working);
                Err(Error::Io {
                    operation: crate::IoOperation::Read,
                    path: marker.clone(),
                    source: std::io::ErrorKind::PermissionDenied.into(),
                })
            },
        )
        .expect_err("a discovery error must not become a panic or a default configuration");
        assert!(matches!(error, Error::Io { operation: crate::IoOperation::Read, path, source }
            if path == marker && source.kind() == std::io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn a_working_directory_that_is_no_longer_there_is_reported_rather_than_guessed_at() {
        let error =
            directory_from(Err(std::io::Error::from(std::io::ErrorKind::NotFound))).expect_err("there is no working directory any more");

        assert!(matches!(&error, Error::Io { path, .. } if path == "."), "{error:?}");
    }

    fn working() -> Utf8PathBuf {
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "has the signature of the user-file lookup that layers_with takes"
    )]
    fn unreadable_user_file() -> Option<Utf8PathBuf> {
        Some(Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fix/invalid.toml"))
    }

    #[test]
    fn the_users_configuration_file_is_read_only_when_it_is_wanted() {
        let (_project, root) = temp();
        let mut common = CommonArgs {
            config: None,
            directory: Some(root),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        };

        let (_root, layers) =
            layers_with(&common, unreadable_user_file, no_manifests, &working()).expect("the user's file is not consulted");
        assert!(layers.entries().is_empty(), "{:?}", layers.entries());

        common.no_user_config = false;
        let error = layers_with(&common, unreadable_user_file, no_manifests, &working()).expect_err("the user's file does not parse");
        assert!(
            matches!(&error, Error::Config { path, .. } if Some(path) == unreadable_user_file().as_ref()),
            "{error:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_working_directory_that_is_not_unicode_is_refused_with_an_explanation() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        let directory = std::path::PathBuf::from(OsString::from_wide(&[0x64, 0xD800]));
        let error = directory_from(Ok(directory)).expect_err("the working directory cannot be named");

        assert!(
            matches!(&error, Error::Config { path, detail } if path == "." && detail.contains("not valid UTF-8")),
            "{error:?}"
        );
    }

    fn project_fixture() -> Utf8PathBuf {
        Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../cargo-spellotron/tests/fixtures/project")
    }

    fn named_config(config: &str, directory: Option<&str>) -> CommonArgs {
        CommonArgs {
            config: Some(Utf8PathBuf::from(config)),
            directory: directory.map(Utf8PathBuf::from),
            no_user_config: true,
            color: crate::commands::ColorMode::Auto,
        }
    }

    #[test]
    fn a_bare_config_file_name_makes_the_working_directory_the_root() {
        let working = crate::path::normalize(&project_fixture()).expect("the fixture path stays inside its file system");

        let (root, layers) =
            layers_with(&named_config("spellotron.toml", None), no_user_file, no_manifests, &working).expect("the named file is read");

        assert_eq!(root, working);
        let sources: Vec<Source> = layers.entries().iter().map(|(source, _)| source.clone()).collect();
        assert_eq!(sources, [Source::Project(working.join("spellotron.toml"))]);
    }

    #[test]
    fn relative_config_and_directory_flags_are_anchored_to_the_working_directory() {
        let working = crate::path::normalize(&project_fixture()).expect("the fixture path stays inside its file system");
        let parent = working.parent().expect("the fixture has a parent").to_owned();

        let (root, _layers) = layers_with(
            &named_config("./project/../project/spellotron.toml", None),
            no_user_file,
            no_manifests,
            &parent,
        )
        .expect("the named file is read");
        assert_eq!(root, working);

        let missing = named_config("missing-spellotron.toml", Some("."));
        let error = layers_with(&missing, no_user_file, no_manifests, &working).expect_err("the named file is absent");
        assert!(
            matches!(&error, Error::Io { path, .. } if *path == working.join("missing-spellotron.toml")),
            "{error:?}"
        );

        let error = layers_with(
            &named_config("spellotron.toml", Some("/../outside")),
            no_user_file,
            no_manifests,
            &working,
        )
        .expect_err("the directory climbs above the file-system root");
        assert!(
            matches!(&error, Error::Io { source, .. } if source.to_string() == "path escapes its filesystem root"),
            "{error:?}"
        );

        let error = layers_with(
            &named_config("/../outside/spellotron.toml", None),
            no_user_file,
            no_manifests,
            &working,
        )
        .expect_err("the configuration file climbs above the file-system root");
        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "/../outside/spellotron.toml" && source.to_string() == "path escapes its filesystem root"),
            "{error:?}"
        );
    }

    const fn no_user_file() -> Option<Utf8PathBuf> {
        None
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "has the signature of the manifest lookup that layers_with takes"
    )]
    fn no_manifests(_directory: &Utf8Path) -> Result<Vec<(Utf8PathBuf, RawConfig)>, Error> {
        Ok(Vec::new())
    }

    #[cfg(unix)]
    #[test]
    fn a_working_directory_that_is_not_text_is_refused_with_an_explanation() {
        // Every message the tool prints is text, so a directory whose name is not says what is
        // wrong rather than failing later with a path nobody can read.
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let directory = std::path::PathBuf::from(OsStr::from_bytes(&[0x64, 0x69, 0x72, 0xff]));
        let error = directory_from(Ok(directory)).expect_err("the working directory cannot be named");

        assert!(
            matches!(&error, Error::Config { path, detail } if path == "." && detail.contains("not valid UTF-8")),
            "{error:?}"
        );
    }
}
