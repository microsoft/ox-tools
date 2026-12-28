// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The user's own configuration file and personal word list.

use camino::Utf8PathBuf;

use super::file::FILE_NAME;
use super::{RawConfig, Source, raw};

/// The user's own configuration file, which applies to every project they work on.
#[must_use]
pub fn user_file() -> Option<Utf8PathBuf> {
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Only the host dirs::config_dir lookup can report no configuration directory; the in-process test seam always supplies one.")]
    let directory = config_directory()?;
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Conversion fails only when the operating system reports a non-UTF-8 configuration directory, which portable test paths cannot produce.")]
    let path = Utf8PathBuf::from_path_buf(directory.join("spellotron").join(FILE_NAME)).ok()?;

    path.is_file().then_some(path)
}

/// The name of the user's personal word list, kept beside their configuration file.
pub const USER_WORDS: &str = "words.txt";

/// Where the user's personal word list lives, whether or not it exists yet.
///
/// A word list by convention rather than by configuration, because the alternative asks someone
/// who wants to accept one word to first learn the configuration format, create a file, and point
/// the second at the first. The editor's "always accept this word" action writes here, and every
/// run reads it if it is there.
#[must_use]
pub fn user_words_path() -> Option<Utf8PathBuf> {
    // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Only the host dirs::config_dir lookup can report no configuration directory; the in-process test seam always supplies one.")]
    let directory = config_directory()?;

    Utf8PathBuf::from_path_buf(directory.join("spellotron").join(USER_WORDS)).ok()
}

#[cfg(not(test))]
// #[gamma::skip(fn_value.none, tag = "native-boundary", reason = "This production-only branch calls dirs::config_dir against the real host; unit tests use an isolated configuration directory.")]
fn config_directory() -> Option<std::path::PathBuf> {
    dirs::config_dir()
}

#[cfg(test)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallible production configuration-directory lookup"
)]
pub(super) fn config_directory() -> Option<std::path::PathBuf> {
    Some(super::harness::config_directory())
}

/// The layer that the user's personal word list contributes, if they have one.
///
/// Expressed as an ordinary layer naming an ordinary word list, so that it accumulates with the
/// project's lists like any other, appears in `spellotron config explain` with the file it came
/// from, and is dropped by `--no-user-config` along with the rest of the user's opinions.
#[must_use]
pub fn user_words_layer() -> Option<(Source, RawConfig)> {
    let path = user_words_path().filter(|path| path.is_file())?;

    let raw = RawConfig {
        vocabulary: Some(raw::RawVocabulary {
            word_files: Some(vec![path.clone()]),
            ..raw::RawVocabulary::default()
        }),
        ..RawConfig::default()
    };

    Some((Source::User(path), raw))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use camino::Utf8PathBuf;

    use crate::config::harness::temp;
    use crate::config::{Source, layers_for, user_words_path};

    #[test]
    fn a_personal_word_list_is_a_layer_of_its_own() {
        // The list is a convention rather than a setting: it is contributed as an ordinary word
        // list so that it accumulates with the project's own and shows up in `config explain`.
        let (_guard, root) = temp();
        let words = user_words_path().expect("a configuration directory");
        fs::create_dir_all(words.parent().expect("a parent directory")).expect("created");
        fs::write(&words, "sesquipedalian\n").expect("written");

        let layers = layers_for(&root).expect("the personal list is read");

        assert_eq!(
            layers.entries().first().map(|(source, _)| source.clone()),
            Some(Source::User(words.clone()))
        );
        assert_eq!(layers.resolve(None).expect("resolves").config.word_files, [words]);
    }

    #[test]
    fn the_personal_word_list_lives_in_the_spellotron_configuration_directory() {
        let expected = crate::config::harness::config_directory().join("spellotron").join("words.txt");
        assert_eq!(user_words_path().map(Utf8PathBuf::into_std_path_buf), Some(expected));
    }
}
