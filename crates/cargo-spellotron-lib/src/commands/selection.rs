// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The arguments that say which files to look at and what to accept in them.
//!
//! Shared by `check` and `fix` rather than written twice. A flag that works on one and is missing
//! from the other is exactly the inconsistency that makes a tool feel unreliable, and two copies
//! of a dozen `#[arg]` attributes drift apart within a release or two.

use camino::{Utf8Path, Utf8PathBuf};
use clap::Args;

use super::layers::anchored;
use crate::Error;
use crate::config::RawConfig;
use crate::diff::Diff;
use crate::run::MAX_JOBS;

pub(crate) fn jobs(value: &str) -> Result<usize, String> {
    let jobs = value
        .parse::<usize>()
        .map_err(|error| format!("`{value}` is not a worker count: {error}"))?;
    if jobs > MAX_JOBS {
        return Err(format!("worker count must be between 0 and {MAX_JOBS}"));
    }

    Ok(jobs)
}

/// Which files to read, and what to check them against.
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are independent command line flags, not a state machine"
)]
#[derive(Debug, Args, Clone)]
pub(crate) struct SelectionArgs {
    /// Files and directories to check, relative to the current directory. Defaults to the project
    /// root, the directory of the configuration file that applies.
    #[arg(value_name = "PATH")]
    pub paths: Vec<Utf8PathBuf>,

    /// A dictionary to check against, named as its Hunspell files are. May be given more than
    /// once, in which case a word any of them knows is accepted.
    #[arg(long, value_name = "LANGUAGE", help_heading = "Dictionary Options")]
    language: Vec<String>,

    /// A directory to search for dictionaries. May be given more than once.
    #[arg(long = "search-path", value_name = "DIR", help_heading = "Dictionary Options")]
    search_paths: Vec<Utf8PathBuf>,

    /// Load the embedded English dictionary for `en_US`. Overrides the configuration.
    #[arg(long, help_heading = "Dictionary Options", conflicts_with = "no_builtin_english_dictionary")]
    use_builtin_english_dictionary: bool,

    /// Do not load the embedded English dictionary. Overrides the configuration.
    #[arg(long, help_heading = "Dictionary Options")]
    no_builtin_english_dictionary: bool,

    /// Discover user and operating-system dictionaries automatically, for every language.
    #[arg(long, help_heading = "Dictionary Options")]
    use_system_dictionaries: bool,

    /// Check files that would otherwise be skipped because of `.gitignore`.
    #[arg(long, help_heading = "File Options")]
    no_ignore: bool,

    /// Descend into hidden directories.
    #[arg(long, help_heading = "File Options")]
    visit_hidden: bool,

    /// A glob a file must match to be checked. May be given more than once.
    #[arg(long = "include", value_name = "GLOB", help_heading = "File Options")]
    include: Vec<String>,

    /// A glob that withdraws a file from checking. May be given more than once.
    #[arg(long = "exclude", value_name = "GLOB", help_heading = "File Options")]
    exclude: Vec<String>,

    /// Do not resolve the relative links in Markdown files.
    #[arg(long, help_heading = "Spelling Options")]
    no_markdown_links: bool,

    /// Recognize an editorial `[sic]` as suppressing the misspelling immediately before it.
    /// Overrides the language-dependent default.
    #[arg(long, help_heading = "Spelling Options", conflicts_with = "no_sic_suppression")]
    sic_suppression: bool,

    /// Do not let an editorial `[sic]` suppress the misspelling before it. Overrides the
    /// language-dependent default.
    #[arg(long, help_heading = "Spelling Options")]
    no_sic_suppression: bool,

    /// The most suggestions to offer for one misspelling.
    #[arg(long, value_name = "N", help_heading = "Spelling Options")]
    max_suggestions: Option<usize>,

    /// The shortest word worth checking.
    #[arg(long, value_name = "N", help_heading = "Spelling Options")]
    min_length: Option<usize>,

    /// Report an English word the project spells two different ways, in its minority spelling.
    ///
    /// Both spellings are in the dictionary, so nothing here is misspelled: the finding is that
    /// the project has drifted. The files are counted to decide which spelling won.
    #[arg(long, help_heading = "Spelling Options")]
    report_english_variants: bool,

    /// A scope to check: comment, doc-comment, string, prose, identifier, or filename.
    ///
    /// Giving this replaces the configured set rather than adding to it, so
    /// `--scope comment` checks comments and nothing else.
    #[arg(long = "scope", value_name = "KIND", help_heading = "Spelling Options")]
    scope: Vec<String>,

    /// A file of known misspellings, `typo,correction` per line. May be given more than once.
    #[arg(long = "correction-file", value_name = "FILE", help_heading = "Vocabulary Options")]
    correction_files: Vec<Utf8PathBuf>,

    /// A file of policy replacements, `word,replacement` per line. May be given more than once.
    #[arg(long = "replacement-file", value_name = "FILE", help_heading = "Vocabulary Options")]
    replacement_files: Vec<Utf8PathBuf>,

    /// A file of forbidden terms, one per non-comment line. May be given more than once.
    #[arg(long = "forbidden-file", value_name = "FILE", help_heading = "Vocabulary Options")]
    forbidden_files: Vec<Utf8PathBuf>,

    /// A term the project forbids outright. May be given more than once.
    #[arg(long = "forbidden", value_name = "WORD", help_heading = "Vocabulary Options")]
    forbidden: Vec<String>,

    /// Do not use the English corrections that ship inside the binary.
    #[arg(long, help_heading = "Vocabulary Options")]
    no_builtin_english_corrections: bool,

    /// A file of extra acceptable words. May be given more than once.
    #[arg(long = "word-file", value_name = "FILE", help_heading = "Vocabulary Options")]
    word_files: Vec<Utf8PathBuf>,

    /// An extra acceptable word. May be given more than once.
    #[arg(long = "word", value_name = "WORD", help_heading = "Vocabulary Options")]
    words: Vec<String>,

    /// Check only lines added or changed by this unified diff (maximum 256 MiB). Use `-` for standard input.
    #[arg(long, value_name = "PATH", help_heading = "File Options")]
    in_diff: Option<Utf8PathBuf>,
}

impl SelectionArgs {
    /// The configuration layer this command line contributes.
    ///
    /// The command line is a layer like any other rather than a set of special cases applied
    /// afterwards. That is what makes `config explain` able to say "the command line set this",
    /// and what stops the precedence rules from growing an exception per flag.
    pub(crate) fn overrides(&self, root: &Utf8Path) -> RawConfig {
        use crate::config::raw::{Languages, RawConfig as Raw, RawDictionary, RawFiles, RawOptions, RawVocabulary};

        let dictionary = RawDictionary {
            language: (!self.language.is_empty()).then(|| Languages::Several(self.language.clone())),
            search_paths: rooted_paths(&self.search_paths, root),
            use_builtin_english_dictionary: builtin_english_dictionary(
                self.use_builtin_english_dictionary,
                self.no_builtin_english_dictionary,
            ),
            use_system_dictionaries: self.use_system_dictionaries.then_some(true),
        };

        let files = RawFiles {
            include: (!self.include.is_empty()).then(|| self.include.clone()),
            exclude: (!self.exclude.is_empty()).then(|| self.exclude.clone()),
            respect_gitignore: self.no_ignore.then_some(false),
            visit_hidden: self.visit_hidden.then_some(true),
            syntax: None,
        };

        let options = RawOptions {
            scope: (!self.scope.is_empty()).then(|| self.scope.clone()),
            min_length: self.min_length,
            skip_acronyms: None,
            skip_words_with_digits: None,
            split_identifiers: None,
            max_suggestions: self.max_suggestions,
            skip_patterns: None,
            markdown_links: self.no_markdown_links.then_some(false),
            report_english_variants: self.report_english_variants.then_some(true),
            sic_suppression: sic_suppression(self.sic_suppression, self.no_sic_suppression),
        };

        let vocabulary = RawVocabulary {
            correction_files: rooted_paths(&self.correction_files, root),
            corrections: None,
            domain_vocabularies: None,
            replacement_files: rooted_paths(&self.replacement_files, root),
            replacements: None,
            forbidden_files: rooted_paths(&self.forbidden_files, root),
            forbidden: (!self.forbidden.is_empty()).then(|| self.forbidden.clone()),
            use_builtin_english_corrections: self.no_builtin_english_corrections.then_some(false),
            word_files: rooted_paths(&self.word_files, root),
            words: (!self.words.is_empty()).then(|| self.words.clone()),
        };

        Raw {
            dictionary: Some(dictionary),
            files: Some(files),
            options: Some(options),
            vocabulary: Some(vocabulary),
            overrides: Vec::new(),
            views: Vec::new(),
        }
    }

    /// Reads the caller-supplied diff, if one was named.
    pub(crate) fn diff(&self) -> Result<Option<Diff>, Error> {
        self.in_diff.as_deref().map(Diff::read).transpose()
    }

    #[must_use]
    // #[gamma::skip(fn_value.bool_false, tag = "timeout", reason = "A false answer for a standard-input diff lets interactive fix prompt on the same standard input, which blocks the test harness.")]
    pub(crate) fn diff_from_stdin(&self) -> bool {
        // #[gamma::skip(bool_expr.negate, relational.eq_to_ne, option.some_to_none, literal.str_to_empty, literal.str_to_xyzzy, tag = "timeout", reason = "Misclassifying a standard-input diff lets interactive fix prompt on the same standard input, which blocks the test harness.")]
        self.in_diff.as_deref() == Some(Utf8Path::new("-"))
    }

    /// The paths to look at: what was asked for, or the project root if nothing was.
    ///
    /// A path that was asked for is made absolute against `working`, the directory the tool was run
    /// from, so that `./docs/a.md` reaches every root-relative consumer under the same key as the
    /// walk of the project root would.
    ///
    /// # Errors
    ///
    /// Fails if a path climbs above the file-system root.
    pub(crate) fn roots(&self, root: &Utf8Path, working: &Utf8Path) -> Result<Vec<Utf8PathBuf>, Error> {
        if self.paths.is_empty() {
            return Ok(vec![root.to_owned()]);
        }

        self.paths.iter().map(|path| anchored(working, path)).collect()
    }
}

fn rooted_paths(paths: &[Utf8PathBuf], root: &Utf8Path) -> Option<Vec<Utf8PathBuf>> {
    (!paths.is_empty()).then(|| {
        paths
            .iter()
            .map(|path| {
                // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "Joining an absolute path onto root yields that absolute path unchanged, because Path::join replaces the base when its argument is absolute, so the clone branch is a shortcut with the same result.")]
                if path.is_relative() { root.join(path) } else { path.clone() }
            })
            .collect()
    })
}

/// The override the conflicting `[sic]` flags express, if either was given.
///
/// The two flags conflict at the parser, so at most one is set; `--sic-suppression` turns the
/// convention on and `--no-sic-suppression` turns it off, and neither says anything when the
/// language-dependent default is left to decide.
const fn sic_suppression(enable: bool, disable: bool) -> Option<bool> {
    match (enable, disable) {
        (true, _) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    }
}

/// The override the conflicting built-in dictionary flags express, if either was given.
///
/// The two flags conflict at the parser, so at most one is set; `--use` opts the embedded
/// dictionary in and `--no` opts it out, and neither says anything when the configuration is left
/// to decide.
const fn builtin_english_dictionary(use_builtin: bool, no_builtin: bool) -> Option<bool> {
    match (use_builtin, no_builtin) {
        (true, _) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::{SelectionArgs, jobs};

    #[test]
    fn nonempty_collection_flags_become_command_line_overrides() {
        let args = SelectionArgs {
            paths: vec![Utf8PathBuf::from("src")],
            language: vec![String::from("en_US")],
            search_paths: vec![Utf8PathBuf::from("dicts")],
            use_builtin_english_dictionary: false,
            no_builtin_english_dictionary: false,
            use_system_dictionaries: false,
            correction_files: vec![Utf8PathBuf::from("corrections.csv")],
            replacement_files: vec![Utf8PathBuf::from("replacements.csv")],
            forbidden_files: vec![Utf8PathBuf::from("forbidden.txt")],
            forbidden: vec![String::from("master")],
            word_files: vec![Utf8PathBuf::from("words.txt")],
            words: vec![String::from("Spellotron")],
            no_builtin_english_corrections: false,
            scope: vec![String::from("comment")],
            min_length: Some(4),
            max_suggestions: Some(3),
            no_ignore: false,
            visit_hidden: false,
            include: vec![String::from("src/**")],
            exclude: vec![String::from("target/**")],
            no_markdown_links: false,
            sic_suppression: false,
            no_sic_suppression: false,
            report_english_variants: true,
            in_diff: None,
        };

        let root = Utf8PathBuf::from("/project");
        let raw = args.overrides(&root);
        let dictionary = raw.dictionary.expect("dictionary");
        let files = raw.files.expect("files");
        let options = raw.options.expect("options");
        let vocabulary = raw.vocabulary.expect("vocabulary");

        assert_eq!(dictionary.search_paths, Some(vec![root.join("dicts")]));
        assert_eq!(vocabulary.correction_files, Some(vec![root.join("corrections.csv")]));
        assert_eq!(vocabulary.word_files, Some(vec![root.join("words.txt")]));
        assert_eq!(vocabulary.words, Some(vec![String::from("Spellotron")]));
        assert_eq!(vocabulary.replacement_files, Some(vec![root.join("replacements.csv")]));
        assert_eq!(vocabulary.forbidden_files, Some(vec![root.join("forbidden.txt")]));
        assert_eq!(vocabulary.forbidden, Some(vec![String::from("master")]));
        assert_eq!(files.include, Some(vec![String::from("src/**")]));
        assert_eq!(options.report_english_variants, Some(true));
    }

    #[test]
    fn regression_boolean_overrides_are_absent_until_requested() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct Selection {
            #[command(flatten)]
            args: SelectionArgs,
        }

        let root = Utf8PathBuf::from("project");
        for (flags, builtin, system, ignore, hidden, links) in [
            (vec![], None, None, None, None, None),
            (
                vec![
                    "--use-builtin-english-dictionary",
                    "--use-system-dictionaries",
                    "--no-ignore",
                    "--visit-hidden",
                    "--no-markdown-links",
                ],
                Some(true),
                Some(true),
                Some(false),
                Some(true),
                Some(false),
            ),
            (vec!["--no-builtin-english-dictionary"], Some(false), None, None, None, None),
        ] {
            let args = Selection::try_parse_from(core::iter::once("selection").chain(flags)).expect("supported selection flags");
            let raw = args.args.overrides(&root);
            let dictionary = raw.dictionary.expect("dictionary override group is constructed");
            let files = raw.files.expect("file override group is constructed");
            let options = raw.options.expect("options override group is constructed");
            assert_eq!(dictionary.use_builtin_english_dictionary, builtin);
            assert_eq!(dictionary.use_system_dictionaries, system);
            assert_eq!(files.respect_gitignore, ignore);
            assert_eq!(files.visit_hidden, hidden);
            assert_eq!(options.markdown_links, links);
        }
    }

    #[test]
    fn explicit_jobs_are_accepted_at_the_ceiling_and_rejected_above_it() {
        assert_eq!(jobs("64"), Ok(64));
        assert!(jobs("65").expect_err("above the ceiling").contains("0 and 64"));
        assert_eq!(jobs("0"), Ok(0));
        assert!(jobs("many").expect_err("not a number").contains("not a worker count"));
    }
}
