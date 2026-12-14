// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The configuration file: where it is, how it is read, and the stack of layers it sits in.

use std::fs;

use camino::{Utf8Path, Utf8PathBuf};

use super::manifest::manifest_layers;
use super::user::{user_file, user_words_layer};
use super::{Layers, RawConfig, Source};
use crate::path::project_ancestors;
use crate::{Error, IoOperation};

/// The name a project's configuration file must have.
pub const FILE_NAME: &str = "spellotron.toml";

/// Reads a configuration file.
///
/// # Errors
///
/// Returns an error when the file cannot be read or its contents are not valid TOML configuration.
pub fn read(path: &Utf8Path) -> Result<RawConfig, Error> {
    let text = fs::read_to_string(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })?;

    parse(path, &text)
}

/// Parses configuration text that came from `path`.
///
/// Separate from [`read`] so that the parser can be tested without a file system, and so that an
/// editor can offer diagnostics for a buffer that has not been saved.
///
/// # Errors
///
/// Returns an error when the text is not valid TOML or violates the configuration schema.
pub fn parse(path: &Utf8Path, text: &str) -> Result<RawConfig, Error> {
    toml::from_str::<RawConfig>(text).map_err(|error| Error::Config {
        path: path.to_owned(),
        detail: error.to_string(),
    })
}

/// Finds the project configuration file at or above `start`, but not above the root of the
/// repository `start` is in.
///
/// Walking upwards is what makes the tool usable from a subdirectory, which is where people
/// actually run it. Stopping at the first file found — rather than merging every file on the way
/// up — keeps the answer to "which file configures this directory?" a single path.
///
/// # Errors
///
/// Returns an error if a repository marker cannot be inspected.
pub fn find_project_file(start: &Utf8Path) -> Result<Option<Utf8PathBuf>, Error> {
    find_project_file_with(start, Utf8Path::try_exists, Utf8Path::is_file)
}

pub(crate) fn find_project_file_with(
    start: &Utf8Path,
    marker_exists: impl FnMut(&Utf8Path) -> std::io::Result<bool>,
    is_file: impl Fn(&Utf8Path) -> bool,
) -> Result<Option<Utf8PathBuf>, Error> {
    for directory in project_ancestors(start, marker_exists) {
        let candidate = directory?.join(FILE_NAME);
        if is_file(&candidate) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Builds the layer stack for a run starting in `directory`.
///
/// The command line layer is added by the caller, because only the caller knows what was asked
/// for; everything below it is discovered here.
///
/// # Errors
///
/// Returns an error when a configuration file exists but cannot be read or parsed, or a repository
/// marker cannot be inspected.
pub fn layers_for(directory: &Utf8Path) -> Result<Layers, Error> {
    layers_with(directory, manifest_layers, find_project_file)
}

fn layers_with(
    directory: &Utf8Path,
    manifest_layers: impl FnOnce(&Utf8Path) -> Result<Vec<(Utf8PathBuf, RawConfig)>, Error>,
    find_project_file: impl FnOnce(&Utf8Path) -> Result<Option<Utf8PathBuf>, Error>,
) -> Result<Layers, Error> {
    let mut layers = Layers::new();

    if let Some((source, raw)) = user_words_layer() {
        layers.push(source, raw);
    }

    if let Some(path) = user_file() {
        layers.push(Source::User(path.clone()), read(&path)?);
    }

    for (path, raw) in manifest_layers(directory)? {
        layers.push(Source::Manifest(path), raw);
    }

    if let Some(path) = find_project_file(directory)? {
        layers.push(Source::Project(path.clone()), read(&path)?);
    }

    Ok(layers)
}

/// The contents of the configuration file written by `spellotron config init`.
///
/// Every setting appears, commented, set to the value the tool would use anyway. A generated file
/// whose settings are all commented out teaches nothing; one that changes behavior on creation
/// surprises. This does neither: uncommenting a line is a no-op until its value is changed, so the
/// file is a menu rather than a trap.
#[must_use]
pub const fn template() -> &'static str {
    include_str!("template.toml")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use camino::{Utf8Path, Utf8PathBuf};

    use super::{FILE_NAME, find_project_file, find_project_file_with, layers_for, layers_with, parse, read, template};
    use crate::Error;
    use crate::config::harness::temp;
    use crate::config::manifest::MANIFEST_NAME;
    use crate::config::raw::Languages;
    use crate::config::{Config, Layers, RawConfig, Source};

    #[test]
    fn a_file_is_read_and_parsed() {
        let (_guard, root) = temp();
        let path = root.join(FILE_NAME);
        fs::write(&path, "[options]\nmin-length = 7\n").expect("written");

        let raw = read(&path).expect("the file parses");

        assert_eq!(raw.options.expect("present").min_length, Some(7));
    }

    #[test]
    fn a_single_language_and_a_list_of_them_are_both_accepted() {
        // Both spellings, because a project that names one language should not have to write a
        // list, and a project that names three should not have to write the key three times.
        let one = parse(Utf8Path::new("spellotron.toml"), "[dictionary]\nlanguage = \"en_US\"\n").expect("a bare string parses");
        let several = parse(
            Utf8Path::new("spellotron.toml"),
            "[dictionary]\nlanguage = [\"de_DE\", \"en_US\"]\n",
        )
        .expect("a list parses");

        let names = |raw: RawConfig| raw.dictionary.and_then(|d| d.language).map(Languages::into_vec);

        assert_eq!(names(one), Some(vec![String::from("en_US")]));
        assert_eq!(names(several), Some(vec![String::from("de_DE"), String::from("en_US")]));
    }

    #[test]
    fn a_language_that_is_neither_a_string_nor_a_list_is_rejected() {
        let error = parse(Utf8Path::new("spellotron.toml"), "[dictionary]\nlanguage = 7\n").expect_err("a number is not a language");

        assert!(matches!(error, Error::Config { .. }), "{error}");
    }

    #[test]
    fn an_empty_language_list_is_reported_against_the_setting_that_holds_it() {
        let raw = parse(Utf8Path::new("spellotron.toml"), "[dictionary]\nlanguage = []\n").expect("an empty list parses");
        let mut layers = Layers::new();
        layers.push(Source::Project(Utf8PathBuf::from("spellotron.toml")), raw);

        let error = layers.resolve(None).expect_err("no language is an error");

        assert!(error.to_string().contains("dictionary.language"), "{error}");
    }

    #[test]
    fn a_missing_file_is_reported_by_name() {
        let (_guard, root) = temp();

        let error = read(&root.join("absent.toml")).expect_err("a missing file is an error");

        assert!(matches!(error, Error::Io { .. }));
        assert!(error.to_string().contains("absent.toml"), "{error}");
    }

    #[test]
    fn a_malformed_file_names_the_file_and_the_problem() {
        let error = parse(Utf8Path::new("spellotron.toml"), "[check\n").expect_err("malformed");

        assert!(matches!(error, Error::Config { .. }));
        assert!(error.to_string().starts_with("cannot use spellotron.toml:"), "{error}");
    }

    #[test]
    fn the_project_file_is_found_in_the_starting_directory() {
        let (_guard, root) = temp();
        let path = root.join(FILE_NAME);
        fs::write(&path, "").expect("written");

        assert_eq!(find_project_file(&root).expect("the marker is readable"), Some(path));
    }

    #[test]
    fn the_project_file_is_found_from_a_subdirectory() {
        // Running from a subdirectory is the normal case, not the exotic one.
        let (_guard, root) = temp();
        let path = root.join(FILE_NAME);
        fs::write(&path, "").expect("written");
        let nested = root.join("crates").join("thing").join("src");
        fs::create_dir_all(&nested).expect("created");

        assert_eq!(find_project_file(&nested).expect("the marker is readable"), Some(path));
    }

    #[test]
    fn the_nearest_project_file_wins() {
        let (_guard, root) = temp();
        fs::write(root.join(FILE_NAME), "").expect("written");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).expect("created");
        let nearer = nested.join(FILE_NAME);
        fs::write(&nearer, "").expect("written");

        assert_eq!(find_project_file(&nested).expect("the marker is readable"), Some(nearer));
    }

    #[test]
    fn the_search_stops_at_the_repository_root() {
        // A checkout must not take its file selection from a directory that merely contains it.
        let start = Utf8Path::new("outer/repository/src");
        let repository_root = |marker: &Utf8Path| Ok(marker == "outer/repository/.git");
        let outer_only = |path: &Utf8Path| path == "outer/spellotron.toml";
        let both = |path: &Utf8Path| path == "outer/spellotron.toml" || path == "outer/repository/spellotron.toml";

        assert_eq!(
            find_project_file_with(start, repository_root, outer_only).expect("readable markers"),
            None
        );
        assert_eq!(
            find_project_file_with(start, repository_root, both).expect("readable markers"),
            Some(Utf8PathBuf::from("outer/repository/spellotron.toml"))
        );
        assert_eq!(
            find_project_file_with(start, |_: &Utf8Path| Ok(false), outer_only).expect("readable markers"),
            Some(Utf8PathBuf::from("outer/spellotron.toml")),
            "outside a repository the search continues upwards"
        );
    }

    #[test]
    fn no_project_file_is_not_an_error() {
        let (_guard, root) = temp();
        let nested = root.join("empty");
        fs::create_dir_all(&nested).expect("created");

        // The ancestors of a temporary directory are not expected to hold a configuration file,
        // but the check has to be robust to a developer who has one at `/`.
        let found = find_project_file(&nested).expect("the marker is readable");

        assert_ne!(found, Some(nested.join(FILE_NAME)));
    }

    #[test]
    fn an_unreadable_repository_marker_prevents_project_file_lookup() {
        let start = Utf8Path::new("outer/repository");
        let error = find_project_file_with(
            start,
            |_| Err(std::io::ErrorKind::PermissionDenied.into()),
            |_| panic!("no configuration may be selected after marker inspection fails"),
        )
        .expect_err("marker errors must reach the caller");
        assert!(matches!(error, Error::Io { operation: crate::IoOperation::Read, path, source }
            if path == start.join(".git") && source.kind() == std::io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn project_discovery_errors_stop_the_layer_stack() {
        let (_guard, root) = temp();
        let marker = root.join(".git");
        let error = layers_with(
            &root,
            |_| Ok(Vec::new()),
            |directory| {
                assert_eq!(directory, root);
                Err(Error::Io {
                    operation: crate::IoOperation::Read,
                    path: marker.clone(),
                    source: std::io::ErrorKind::PermissionDenied.into(),
                })
            },
        )
        .expect_err("a discovery error must not become a panic or an empty layer stack");
        assert!(matches!(error, Error::Io { operation: crate::IoOperation::Read, path, source }
            if path == marker && source.kind() == std::io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn the_layers_of_a_run_come_from_the_home_and_project_directories() {
        let (_guard, root) = temp();
        let bare = root.join("bare");
        fs::create_dir_all(&bare).expect("created");

        // Neither the home directory this child was given nor the temporary directory holds a
        // configuration file, so there is nothing to layer and the defaults stand alone.
        let nothing = layers_for(&bare).expect("nothing to read");

        assert!(nothing.entries().is_empty(), "{:?}", nothing.entries());
        assert_eq!(
            nothing.resolve(None).expect("the defaults resolve").config.min_length,
            Config::default().min_length
        );

        let directory = super::super::user::config_directory().expect("the test owns its configuration directory");
        let user = Utf8PathBuf::from_path_buf(directory.join("spellotron").join(FILE_NAME)).expect("a UTF-8 path");
        fs::create_dir_all(user.parent().expect("a parent directory")).expect("created");
        fs::write(&user, "[options]\nmin-length = 9\nskip-acronyms = false\n").expect("written");

        let project = root.join(FILE_NAME);
        fs::write(&project, "[options]\nmin-length = 4\n").expect("written");

        let layers = layers_for(&root).expect("both files are read");
        let sources: Vec<Source> = layers.entries().iter().map(|(source, _)| source.clone()).collect();

        assert_eq!(sources, [Source::User(user), Source::Project(project)]);

        let resolved = layers.resolve(None).expect("the settings resolve");

        // The project's file wins where the two disagree, and the user's stands where it is silent.
        assert_eq!(resolved.config.min_length, 4);
        assert!(!resolved.config.skip_acronyms);
    }

    #[test]
    fn a_malformed_user_or_project_file_fails_the_layer_stack() {
        let (_guard, root) = temp();
        let project = root.join(FILE_NAME);
        fs::write(&project, "[options\n").expect("written");

        let error = layers_for(&root).expect_err("the malformed project file is reported");
        assert!(matches!(&error, Error::Config { path, .. } if *path == project), "{error:?}");

        let directory = super::super::user::config_directory().expect("the test owns its configuration directory");
        let user = Utf8PathBuf::from_path_buf(directory.join("spellotron").join(FILE_NAME)).expect("a UTF-8 path");
        fs::create_dir_all(user.parent().expect("a parent directory")).expect("created");
        fs::write(&user, "[options\n").expect("written");

        let error = layers_for(&root).expect_err("the malformed user file is reported first");
        assert!(matches!(&error, Error::Config { path, .. } if *path == user), "{error:?}");
    }

    #[test]
    fn a_dedicated_configuration_file_beats_the_manifest_beside_it() {
        let (_guard, root) = temp();
        fs::write(
            root.join(MANIFEST_NAME),
            "[package]\nname = \"thing\"\n\n[package.metadata.spellotron]\noptions.min-length = 6\noptions.skip-acronyms = false\n",
        )
        .expect("written");
        fs::write(root.join(FILE_NAME), "[options]\nmin-length = 4\n").expect("written");

        let config = layers_for(&root).expect("both are read").resolve(None).expect("resolves").config;

        assert_eq!(config.min_length, 4, "the dedicated file decides what it mentions");
        assert!(!config.skip_acronyms, "and the manifest still decides what it does not");
    }

    #[test]
    fn the_generated_template_is_a_valid_configuration() {
        // The template ships in the binary, so a mistake in it is a mistake every new user meets.
        let raw = toml::from_str::<RawConfig>(template()).expect("the template must parse");

        assert!(raw.overrides.is_empty(), "the template must not change behavior on creation");
    }

    #[test]
    fn the_generated_template_mentions_every_setting() {
        let text = template();

        for key in [
            "language",
            "search-paths",
            "use-builtin-english-dictionary",
            "use-system-dictionaries",
            "correction-files",
            "corrections",
            "domain-vocabularies",
            "replacement-files",
            "replacements",
            "forbidden-files",
            "forbidden",
            "use-builtin-english-corrections",
            "word-files",
            "words",
            "include",
            "exclude",
            "respect-gitignore",
            "visit-hidden",
            "syntax",
            "scope",
            "min-length",
            "skip-acronyms",
            "skip-words-with-digits",
            "split-identifiers",
            "max-suggestions",
            "skip-patterns",
            "markdown-links",
            "report-english-variants",
            "sic-suppression",
        ] {
            assert!(text.contains(key), "the template does not mention `{key}`");
        }
    }
}
