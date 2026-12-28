// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Raw deserialized configuration: every setting optional, preserving layer semantics.
//!
//! [`RawConfig`] is the direct Serde output of a `spellotron.toml` file. Every field is
//! `Option` so that an absent setting never silently resets a lower layer's value.

use std::collections::BTreeMap;

use camino::Utf8PathBuf;
use serde::Deserialize;

/// A configuration file exactly as written, with every setting optional.
///
/// The optionality is the point: a layer that does not mention a setting must not be able to
/// silently reset it to a default, which is what a `Deserialize` implementation with `#[serde(default)]`
/// on the resolved type would do. Absent and "set to the default value" are different facts, and
/// only one of them should displace a lower layer.
///
/// `deny_unknown_fields` is deliberate. A misspelled key in a spell checker's own configuration
/// that is silently ignored is a bad joke, and the failure mode — the setting appears not to work,
/// with no message — costs far more time than a rejected file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawConfig {
    /// Which dictionary to check against.
    pub dictionary: Option<RawDictionary>,

    /// Which files to check.
    pub files: Option<RawFiles>,

    /// What to check within those files, and how strictly.
    pub options: Option<RawOptions>,

    /// Words to accept, correct, replace, or discover.
    pub vocabulary: Option<RawVocabulary>,

    /// Per-path adjustments, applied in the order written.
    #[serde(default)]
    pub overrides: Vec<RawOverride>,

    /// Typed extraction views, applied in the order written.
    #[serde(default)]
    pub views: Vec<RawView>,
}

/// One language name, or a list of them.
///
/// Both spellings are accepted because both are natural: `language = "en_US"` is what almost
/// every project writes, and `language = ["de_DE", "en_US"]` is what a project with German
/// comments and English identifiers needs. Requiring the list form everywhere would tax the
/// common case to serve the rare one, and requiring a differently named key for the list form
/// would give the same setting two names.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Languages {
    /// `language = "en_US"`.
    One(String),

    /// `language = ["de_DE", "en_US"]`.
    Several(Vec<String>),
}

/// One correction, or an ordered list of plausible corrections.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Corrections {
    /// `recieve = "receive"`.
    One(String),

    /// `aache = ["ache", "cache"]`.
    Several(Vec<String>),
}

impl Corrections {
    /// The corrections, in the order they were written.
    #[must_use]
    pub(crate) fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(correction) => vec![correction],
            Self::Several(corrections) => corrections,
        }
    }
}

impl Languages {
    /// The names, in the order they were written.
    #[must_use]
    pub(crate) fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(language) => vec![language],
            Self::Several(languages) => languages,
        }
    }
}

/// The `[dictionary]` table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawDictionary {
    /// The dictionary or dictionaries to use, named as their Hunspell files are.
    pub(crate) language: Option<Languages>,

    /// Directories to search for `<language>.aff` and `<language>.dic`.
    pub search_paths: Option<Vec<Utf8PathBuf>>,

    /// Whether the embedded English dictionary is loaded for `en_US`.
    pub use_builtin_english_dictionary: Option<bool>,

    /// Whether user and operating-system dictionary directories are discovered automatically.
    pub use_system_dictionaries: Option<bool>,
}

/// The `[files]` table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawFiles {
    /// Globs a file must match to be checked.
    pub include: Option<Vec<String>>,

    /// Globs that withdraw a file from checking, applied after `include`.
    pub exclude: Option<Vec<String>>,

    /// Whether to honor `.gitignore` and its relatives.
    pub respect_gitignore: Option<bool>,

    /// Whether to descend into hidden directories.
    pub visit_hidden: Option<bool>,

    /// Globs mapped to the syntax to read the matching files as.
    ///
    /// A file whose extension the tool does not recognize is skipped, which is the safe default
    /// and a blunt one: a `.inc`, a `.tpl`, or a template with no extension at all has comments in
    /// it like any other source file. This says how to read them without waiting for the language
    /// table to grow.
    pub syntax: Option<BTreeMap<String, String>>,
}

/// The `[options]` table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawOptions {
    /// Which kinds of text to check, including source segments and file names.
    pub scope: Option<Vec<String>>,

    /// The shortest word worth checking.
    pub min_length: Option<usize>,

    /// Whether to skip words written entirely in capitals.
    pub skip_acronyms: Option<bool>,

    /// Whether to skip words containing a digit.
    pub skip_words_with_digits: Option<bool>,

    /// Whether to break identifiers into their component words.
    pub split_identifiers: Option<bool>,

    /// The most suggestions to offer for one misspelling.
    pub max_suggestions: Option<usize>,

    /// Regular expressions whose matches are not checked.
    ///
    /// For the false positives that have a shape rather than a spelling: license headers, hashes,
    /// ticket identifiers, `@author` lines. A word list entry per instance is the alternative, and
    /// it does not converge.
    pub skip_patterns: Option<Vec<String>>,

    /// Whether the relative links in a Markdown file are resolved against the tree.
    pub markdown_links: Option<bool>,

    /// Whether a word the project spells two ways is reported in its minority spelling.
    pub report_english_variants: Option<bool>,

    /// Whether an editorial `[sic]` suppresses the misspelling immediately before it.
    ///
    /// Unset by default, so that the setting can take its language-dependent default: on when the
    /// first configured dictionary is English, off otherwise.
    pub sic_suppression: Option<bool>,
}

/// The `[vocabulary]` table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawVocabulary {
    /// Files of known misspellings, `typo,correction[,correction]` per line, `#` for comments.
    pub correction_files: Option<Vec<Utf8PathBuf>>,

    /// Known misspellings specified directly in configuration.
    pub(crate) corrections: Option<BTreeMap<String, Corrections>>,

    /// Domain vocabularies that ship inside Spellotron.
    pub domain_vocabularies: Option<Vec<String>>,

    /// CSV files of words to replace even when the dictionary accepts them.
    pub replacement_files: Option<Vec<Utf8PathBuf>>,

    /// Policy replacements specified directly in configuration.
    pub replacements: Option<BTreeMap<String, String>>,

    /// Files of words the project forbids outright, one term per non-comment line.
    pub forbidden_files: Option<Vec<Utf8PathBuf>>,

    /// Words the project forbids outright, specified directly in configuration.
    pub forbidden: Option<Vec<String>>,

    /// Whether to consult the English corrections that ship inside the binary.
    pub use_builtin_english_corrections: Option<bool>,

    /// Word list files, one word per line, `#` for comments.
    pub word_files: Option<Vec<Utf8PathBuf>>,

    /// Words accepted directly in configuration.
    pub words: Option<Vec<String>>,
}

/// An `[[overrides]]` block.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawOverride {
    /// Globs selecting the files this block applies to.
    pub paths: Vec<String>,

    /// The settings to change for those files.
    pub options: Option<RawOptions>,

    /// Dictionary additions for those files.
    pub dictionary: Option<RawDictionary>,

    /// Vocabulary additions and analysis policy for those files.
    pub vocabulary: Option<RawVocabulary>,

    /// Extraction views to add for those files.
    pub views: Option<Vec<RawView>>,
}

/// A `[[views]]` block: a glob of files, a format, and the values to select from them.
///
/// Like `[[overrides]]`, views accumulate across layers rather than replacing, and the first block
/// whose `paths` match a file decides how it is read. `deny_unknown_fields` catches a misspelled
/// key the same way it does everywhere else in this file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawView {
    /// Globs, relative to the project root, selecting the files this view reads.
    pub paths: Vec<String>,

    /// The structured format to read those files as: `json`, `yaml`, `toml`, or `xml`.
    ///
    /// Optional: when omitted it is inferred from the file's language, which covers `json`, `yaml`,
    /// and `toml`. An XML view must set this explicitly, because its selectors use a different
    /// grammar that has to be known when the view is compiled.
    pub format: Option<String>,

    /// The values to select and the kind to check each as.
    #[serde(default)]
    pub select: Vec<RawSelect>,
}

/// A `[[views.select]]` block: one selector, the kind it assigns, and whether it is Markdown.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RawSelect {
    /// The selector naming the values this select applies to.
    pub path: String,

    /// The kind to check the selected values as: `prose`, `string`, `identifier`, or `doc-comment`.
    pub kind: String,

    /// Whether to interpret each selected value as Markdown.
    #[serde(default)]
    pub markdown: bool,
}
