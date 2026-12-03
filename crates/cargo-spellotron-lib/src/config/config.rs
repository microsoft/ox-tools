// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, BTreeSet};

use camino::Utf8PathBuf;
use cargo_spellotron_engine::{Policy, SegmentKind, WordList};

use crate::{Error, views};

/// The settings in force for one file, with every question already answered.
///
/// Resolution happens once, before any checking, so that nothing downstream has to know that
/// layers existed. A checker that consults configuration while it works is a checker whose
/// behavior cannot be explained without replaying its inputs.
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are independent on/off settings, not a state machine"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The dictionaries to check against, named as their Hunspell files are, in the order they
    /// are consulted. Never empty.
    pub languages: Vec<String>,

    /// Directories to search for the dictionary, in order. Always consulted, whatever
    /// [`Config::use_system_dictionaries`] is set to.
    pub search_paths: Vec<Utf8PathBuf>,

    /// Whether the embedded English dictionary is loaded for `en_US`.
    pub use_builtin_english_dictionary: bool,

    /// Whether user and operating-system dictionary directories are discovered automatically.
    pub use_system_dictionaries: bool,

    /// Files of known misspellings to load, in the order they are loaded, later entries winning.
    pub correction_files: Vec<Utf8PathBuf>,

    /// Known misspellings specified directly in configuration.
    pub corrections: BTreeMap<String, Vec<String>>,

    /// Domain vocabularies that ship inside Spellotron.
    pub domain_vocabularies: Vec<String>,

    /// CSV replacement files to load before applying [`Config::replacements`].
    pub replacement_files: Vec<Utf8PathBuf>,

    /// Words reported however they are spelled, each with what to write instead.
    pub replacements: BTreeMap<String, String>,

    /// Files of forbidden terms to load, in the order they are loaded.
    pub forbidden_files: Vec<Utf8PathBuf>,

    /// Words the project forbids outright, reported before dictionary acceptance and never fixed
    /// unattended.
    pub forbidden: BTreeSet<String>,

    /// Whether the English corrections that ship inside the binary are consulted.
    pub use_builtin_english_corrections: bool,

    /// Word list files to load.
    pub word_files: Vec<Utf8PathBuf>,

    /// Words accepted without a file.
    pub words: Vec<String>,

    /// Globs a file must match to be checked.
    pub include: Vec<String>,

    /// Globs that withdraw a file from checking.
    pub exclude: Vec<String>,

    /// Whether to honor `.gitignore`.
    pub respect_gitignore: bool,

    /// Whether to descend into hidden directories.
    pub visit_hidden: bool,

    /// Globs mapped to the source syntax the matching files are read as.
    pub syntax: BTreeMap<String, String>,

    /// Which source segments and path components to check.
    pub segments: Vec<SegmentKind>,

    /// The shortest word worth checking.
    pub min_length: usize,

    /// Whether to skip words written entirely in capitals.
    pub skip_acronyms: bool,

    /// Whether to skip words containing a digit.
    pub skip_words_with_digits: bool,

    /// Whether to break identifiers into their component words.
    pub split_identifiers: bool,

    /// The most suggestions to offer for one misspelling.
    pub max_suggestions: usize,

    /// Regular expressions whose matches are not checked.
    pub skip_patterns: Vec<String>,

    /// Whether the relative links in a Markdown file are resolved against the tree.
    pub markdown_links: bool,

    /// Whether a word the project spells two ways is reported in its minority spelling.
    pub report_english_variants: bool,

    /// Whether an editorial `[sic]` suppresses the misspelling immediately before it.
    pub sic_suppression: bool,

    /// Typed extraction views, in the order they were written, first match winning per file.
    pub views: Vec<views::ViewRule>,
}

impl Config {
    /// Whether a segment of `kind` should be checked.
    #[must_use]
    pub(crate) fn checks(&self, kind: SegmentKind) -> bool {
        self.segments.contains(&kind)
    }

    /// The engine policy these settings describe with its loaded project words.
    #[must_use]
    pub(crate) fn policy_with_allowed(&self, allowed: WordList) -> Policy {
        Policy::builder()
            .minimum_word_length(self.min_length)
            .skip_acronyms(self.skip_acronyms)
            .skip_words_with_digits(self.skip_words_with_digits)
            .maximum_suggestions(self.max_suggestions)
            .allowed_words(allowed)
            .build()
    }
}

impl Default for Config {
    /// The settings that apply when nothing has been configured at all.
    ///
    /// These are chosen so that the first run of the tool on an unprepared repository is useful
    /// rather than overwhelming: comments and documentation are checked, string literals are not,
    /// and the noisiest categories of non-word are skipped. Every one of them can be turned up,
    /// and a project that wants the strictest reading can have it by asking.
    fn default() -> Self {
        Self {
            languages: vec![String::from("en_US")],
            search_paths: Vec::new(),
            use_builtin_english_dictionary: true,
            use_system_dictionaries: false,
            correction_files: Vec::new(),
            corrections: BTreeMap::new(),
            domain_vocabularies: Vec::new(),
            replacement_files: Vec::new(),
            replacements: BTreeMap::new(),
            forbidden_files: Vec::new(),
            forbidden: BTreeSet::new(),
            use_builtin_english_corrections: true,
            word_files: Vec::new(),
            words: Vec::new(),
            include: Vec::new(),
            exclude: Vec::new(),
            respect_gitignore: true,
            visit_hidden: false,
            syntax: BTreeMap::new(),
            // String literals are excluded by default because most of them are not prose: they are
            // format strings, keys, and test fixtures. A project whose strings are user-facing text
            // can add `string` and get real value from it, which is a decision only that project
            // can make.
            segments:
            // #[gamma::skip(collection.reverse_vec, tag = "unordered-set", reason = "Scope selection uses contains, so reversing the default membership list selects the same segments; display order and opaque cache fingerprints are not semantic set identity.")]
            vec![SegmentKind::Comment, SegmentKind::DocComment, SegmentKind::Prose],
            min_length: 3,
            skip_acronyms: true,
            skip_words_with_digits: true,
            split_identifiers: true,
            max_suggestions: 5,
            skip_patterns: Vec::new(),
            // On by default, unlike the settings above it, because it costs a lookup per link and
            // cannot be wrong about a matter of taste: a link either resolves or it does not.
            markdown_links: true,
            // Off, like the counting pass it reads: which spelling of a word a project wants is a
            // matter of taste until the project says otherwise.
            report_english_variants: false,
            // The language-dependent default is applied during resolution once the dictionary
            // language is known; the struct default is the English answer, matching the default
            // `en_US` language.
            sic_suppression: true,
            views: Vec::new(),
        }
    }
}

/// The segment kind a configuration name refers to.
pub(crate) fn segment_kind(name: &str) -> Result<SegmentKind, Error> {
    const KINDS: [SegmentKind; 6] = [
        SegmentKind::Comment,
        SegmentKind::DocComment,
        SegmentKind::StringLiteral,
        SegmentKind::Prose,
        SegmentKind::Identifier,
        SegmentKind::FileName,
    ];

    KINDS.into_iter().find(|kind| kind.name() == name).ok_or_else(|| {
        let known = KINDS.map(SegmentKind::name).join(", ");

        Error::Setting {
            key: String::from("options.scope"),
            detail: format!("`{name}` is not a check scope; expected one of {known}"),
        }
    })
}

#[cfg(test)]
mod tests {
    use cargo_spellotron_engine::{SegmentKind, WordList};

    use super::{Config, segment_kind};
    use crate::Error;

    #[test]
    fn the_defaults_check_prose_and_comments_but_not_string_literals() {
        let config = Config::default();

        assert!(config.checks(SegmentKind::Comment));
        assert!(config.checks(SegmentKind::DocComment));
        assert!(config.checks(SegmentKind::Prose));
        assert!(!config.checks(SegmentKind::StringLiteral));
    }

    #[test]
    fn the_defaults_carry_into_the_engine_policy() {
        let policy = Config::default().policy_with_allowed(WordList::new());

        assert_eq!(policy.minimum_word_length(), 3);
        assert!(policy.skips_acronyms());
        assert!(policy.skips_words_with_digits());
        assert_eq!(policy.maximum_suggestions(), 5);
    }

    #[test]
    fn the_policy_reflects_changed_settings() {
        let config = Config {
            min_length: 1,
            skip_acronyms: false,
            ..Config::default()
        };

        let policy = config.policy_with_allowed(WordList::new());

        assert_eq!(policy.minimum_word_length(), 1);
        assert!(!policy.skips_acronyms());
    }

    #[test]
    fn segment_names_map_to_kinds() {
        assert_eq!(segment_kind("comment").expect("known"), SegmentKind::Comment);
        assert_eq!(segment_kind("doc-comment").expect("known"), SegmentKind::DocComment);
        assert_eq!(segment_kind("string").expect("known"), SegmentKind::StringLiteral);
        assert_eq!(segment_kind("prose").expect("known"), SegmentKind::Prose);
        assert_eq!(segment_kind("filename").expect("known"), SegmentKind::FileName);
    }

    #[test]
    fn an_unknown_segment_name_lists_the_ones_that_exist() {
        let error = segment_kind("commnet").expect_err("unknown names are refused");

        assert!(
            matches!(
                &error,
                Error::Setting { key, detail } if key == "options.scope"
                    && detail == "`commnet` is not a check scope; expected one of comment, doc-comment, string, prose, identifier, filename"
            ),
            "{error:?}"
        );

        let message = error.to_string();
        assert!(message.contains("commnet"), "{message}");
        assert!(message.contains("doc-comment"), "the message must list the alternatives: {message}");
    }
}

#[cfg(test)]
mod service_regressions {
    use camino::Utf8Path;
    use cargo_spellotron_engine::{Dictionary, Language, WordChecker};

    use super::*;
    use crate::profile::{Fixed, Profile as _};

    #[test]
    fn default_checking_splits_identifiers_and_respects_editorial_sic() {
        let config = Config::default();
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "2\nword\nother\n").unwrap(),
            config.policy_with_allowed(WordList::new()),
        );
        let resolved = Fixed::new(config, checker).for_path(Utf8Path::new("notes.txt")).unwrap();
        let mut words = Vec::new();
        crate::vocabulary::walk(&resolved, Language::PlainText, "wordOther", &mut |word| words.push(word.to_owned()))
            .expect("the checker builds");
        assert_eq!(words, ["word", "Other"]);
        let mut scratch = crate::run::EditorScratch::default();
        assert_eq!(
            scratch
                .check(&resolved, Utf8Path::new("notes.txt"), Language::PlainText, "qqzz [sic]")
                .unwrap(),
            []
        );
        assert_eq!(
            scratch
                .check(&resolved, Utf8Path::new("notes.txt"), Language::PlainText, "qqzz")
                .unwrap()
                .len(),
            1
        );
    }
}
