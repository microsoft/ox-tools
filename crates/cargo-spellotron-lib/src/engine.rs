// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Checker construction: wires configuration into a [`WordChecker`](cargo_spellotron_engine::WordChecker).
//!
//! This module bridges the application's resolved configuration with the engine crate's checking
//! primitives, loading dictionaries, word lists, corpora, and policy into a ready-to-use checker.

use core::fmt;
use std::borrow::Cow;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::{fs, io};

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Corpus, Dictionary, Inheritance, Tokenizer, WordChecker, WordList};

use crate::config::Config;
use crate::corrections::{self, EnglishLocales};
use crate::{Error, IoOperation, builtin, dictionary};

type InputObserver<'a> = dyn FnMut(&Utf8Path, &[u8]) + 'a;

/// Builds the checker described by `config`.
///
/// Relative paths written in a configuration file have already been resolved against the file that
/// wrote them, by [`crate::config::Layers::resolve`]: a project's word list belongs to the project,
/// and should be found whichever directory the tool was run from. What reaches here still relative
/// therefore came from the command line, and `base` — the directory the run is rooted at — is what
/// those are resolved against, so that a path typed at a shell means what the shell means by it.
///
/// # Errors
///
/// Returns an error when a dictionary, word list, or corpus cannot be loaded or parsed.
pub fn build(config: &Config, base: &Utf8Path) -> Result<WordChecker, Error> {
    let sources = dictionary_sources(config, base)?;
    let mut dictionary = dictionary::load_all(&sources)?;
    let allowed = allowed(config, base, &mut dictionary)?;
    let policy = config.policy_with_allowed(allowed);
    let tokenizer = Tokenizer::new().with_split_identifiers(config.split_identifiers);

    Ok(WordChecker::new(dictionary, policy)
        .with_tokenizer(tokenizer)
        .with_corpus(corrections(config, base)?))
}

#[cfg(test)]
pub(crate) fn build_observed(config: &Config, base: &Utf8Path, observe: &mut InputObserver<'_>) -> Result<WordChecker, Error> {
    build_from(config, read_inputs(config, base, observe)?)
}

/// Everything a checker build reads from disk, read, observed and validated, but not yet parsed
/// into a checker.
///
/// Splitting this from parsing the dictionaries lets a run fingerprint its inputs, and answer every
/// file from the findings cache, without paying for a checker it never consults. The project's own
/// words and corrections are validated here all the same, so a mistake in them is still reported
/// before any file is read.
pub(crate) struct Inputs {
    dictionaries: dictionary::ReadDictionaries,
    allowed: Allowed,
    correction_files: Vec<(Utf8PathBuf, String)>,
}

impl fmt::Debug for Inputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inputs")
            .field("dictionaries", &self.dictionaries)
            .field("allowed", &self.allowed)
            .field(
                "correction_files",
                &self.correction_files.iter().map(|(path, _text)| path).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl Inputs {
    /// Whether the configuration accepts words by a model, which only a parsed dictionary can
    /// validate; such a profile builds its checker up front, so a mistake in one is still reported
    /// before any file is read.
    pub(crate) const fn has_model_entries(&self) -> bool {
        !self.allowed.models.is_empty()
    }
}

/// Reads and observes every on-disk input of the checker `config` describes, in the order a build
/// consumes them, and validates everything but the dictionaries.
///
/// # Errors
///
/// Returns an error when a dictionary is missing, an input cannot be read as UTF-8 text, or a
/// configured word, word file, correction or correction file is malformed.
pub(crate) fn read_inputs(config: &Config, base: &Utf8Path, observe: &mut InputObserver<'_>) -> Result<Inputs, Error> {
    let sources = dictionary_sources(config, base)?;
    let dictionaries = dictionary::read_observed(&sources, observe)?;
    let mut read_all = |paths: &[Utf8PathBuf]| {
        resolved_paths(paths, base)
            .into_iter()
            .map(|path| observed_text(&path, observe).map(|text| (path, text)))
            .collect::<Result<Vec<_>, Error>>()
    };
    let word_files = read_all(&config.word_files)?;
    let correction_files = read_all(&config.correction_files)?;

    let mut allowed = Allowed::new(config)?;
    for (path, text) in &word_files {
        add_word_file(&mut allowed, path, text)?;
    }
    add_inline_words(&mut allowed, &config.words)?;

    let mut corrections = Corpus::new();
    for (path, text) in &correction_files {
        extend(&mut corrections, path, text.clone())?;
    }
    extend_inline_corrections(config, &mut corrections)?;

    Ok(Inputs {
        dictionaries,
        allowed,
        correction_files,
    })
}

/// Parses `inputs`, read by [`read_inputs`] for the same `config`, into the checker it describes.
///
/// # Errors
///
/// Returns an error when a dictionary cannot be parsed or does not know a configured model word.
pub(crate) fn build_from(config: &Config, inputs: Inputs) -> Result<WordChecker, Error> {
    let mut dictionary = dictionary::parse_read(&inputs.dictionaries)?;
    let allowed = inputs.allowed.accept(&mut dictionary)?;
    let policy = config.policy_with_allowed(allowed);
    let tokenizer = Tokenizer::new().with_split_identifiers(config.split_identifiers);

    let mut corpus =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "bundled_corrections returns Err only from extending the corpus with the compile-time regional corrections, which its own directive shows is unreachable.")]
        bundled_corrections(config)?;
    for (path, text) in inputs.correction_files {
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "read_inputs already parsed this same text into a corpus and returned its error, so it parses here.")]
        extend(&mut corpus, &path, text)?;
    }
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "read_inputs already added these same inline corrections to a corpus and returned their error, so they parse here.")]
    extend_inline_corrections(config, &mut corpus)?;

    Ok(WordChecker::new(dictionary, policy).with_tokenizer(tokenizer).with_corpus(corpus))
}

/// Every dictionary source to load, across every configured language, in a stable order.
///
/// A missing dictionary for any language is an error even when the others were found. The
/// alternative — carry on with what loaded — means a typo in one language name silently turns a
/// bilingual project into a monolingual one, and the only symptom is a page of misspellings in the
/// language that quietly went away. A non-English language with no bundled dictionary therefore
/// needs an explicit path or system discovery, and says so rather than passing empty-handed.
fn dictionary_sources(config: &Config, base: &Utf8Path) -> Result<Vec<dictionary::Source>, Error> {
    if config.languages.is_empty() {
        // `Config::languages` is never empty: the default is `["en_US"]`, and an empty list in a
        // configuration file is rejected when it is resolved.
        return Err(Error::Setting {
            key: String::from("dictionary.language"),
            detail: String::from("at least one language is required"),
        });
    }

    let explicit = resolved_paths(&config.search_paths, base);
    let mut sources = Vec::new();

    for language in &config.languages {
        let language_sources = dictionary::collect_sources(
            language,
            &explicit,
            config.use_builtin_english_dictionary,
            config.use_system_dictionaries,
        );

        if language_sources.is_empty() {
            return Err(Error::DictionaryNotFound {
                language: language.clone(),
                searched: dictionary::searched_directories(&explicit, config.use_system_dictionaries),
            });
        }

        sources.extend(language_sources);
    }

    Ok(sources)
}

fn observed_text(path: &Utf8Path, observe: &mut InputObserver<'_>) -> Result<String, Error> {
    let bytes = fs::read(path).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })?;
    observe(path, &bytes);
    String::from_utf8(bytes).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })
}

/// The known misspellings this configuration consults.
///
/// The bundled corpus first and the project's own after it, because the later entry for a word
/// wins: a project that disagrees with a bundled correction says so by writing its own, which is
/// the only way to disagree with a file it cannot edit. The bundled corpus is English, so it is
/// consulted only when an English dictionary is configured, but a project's own correction files
/// are language-independent and are always loaded.
fn corrections(config: &Config, base: &Utf8Path) -> Result<Corpus, Error> {
    let mut corpus =
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "bundled_corrections returns Err only from extending the corpus with the compile-time regional corrections, which its own directive shows is unreachable.")]
        bundled_corrections(config)?;

    for path in resolved_paths(&config.correction_files, base) {
        let text = fs::read_to_string(&path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.clone(),
            source,
        })?;

        extend(&mut corpus, &path, text)?;
    }

    extend_inline_corrections(config, &mut corpus)?;

    Ok(corpus)
}

/// The bundled corpus, validated once per process rather than on every checker build.
///
/// It is only ever cloned, never asked about a word, so each clone shares the borrowed text and
/// builds its own index only if its run asks it something.
static VALIDATED_CORRECTIONS: LazyLock<Corpus> = LazyLock::new(|| {
    let mut corpus = Corpus::new();
    corpus
        .extend_from_text(builtin::CORRECTIONS)
        .expect("the bundled corpus is compile-time text, and a unit test in this module parses it");
    corpus
});

/// The bundled correction corpora this configuration consults, validated once per process for each
/// set of English locales rather than on every checker build.
///
/// The remembered corpora are only ever cloned, never asked about a word, so each clone shares the
/// borrowed text and builds its own index only if its run asks it something.
fn bundled_corrections(config: &Config) -> Result<Corpus, Error> {
    static VALIDATED: Mutex<Vec<(EnglishLocales, Corpus)>> = Mutex::new(Vec::new());

    let Some(locales) = builtin::english_correction_locales(config) else {
        return Ok(Corpus::new());
    };

    let mut validated = VALIDATED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_locales, corpus)) = validated.iter().find(|(known, _corpus)| *known == locales) {
        return Ok(corpus.clone());
    }

    let mut corpus = VALIDATED_CORRECTIONS.clone();
    if let Some(regional) = corrections::regional_corrections(&locales) {
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The regional corrections are generated from compile-time text that the internals test proves parses, so the error branch is unreachable.")]
        extend(&mut corpus, Utf8Path::new(BUNDLED_CORRECTIONS), regional)?;
    }

    // #[gamma::skip(stmt.delete_call, tag = "performance-only", reason = "The remembered entry is only a cache: without it every call clones the same validated bundled corpus and extends it with the same compile-time regional text, returning an identical corpus.")]
    validated.push((locales, corpus.clone()));

    Ok(corpus)
}

fn extend_inline_corrections(config: &Config, corpus: &mut Corpus) -> Result<(), Error> {
    if
    // #[gamma::skip(cond.always_true, tag = "equivalent", reason = "For an empty correction map the mutated unconditional body iterates zero entries, joins zero lines into an empty string, and Corpus::extend_from_text(\"\") succeeds without changing the corpus. Both paths return Ok(()).")]
    !config.corrections.is_empty() {
        for (word, corrections) in &config.corrections {
            if word.is_empty() || word.chars().any(|character| character.is_whitespace() || character.is_control()) || word.contains(',') {
                return Err(inline_correction_error(word, "the typo must be one non-whitespace token"));
            }
            if corrections.is_empty() {
                return Err(inline_correction_error(word, "at least one correction is required"));
            }
            if corrections
                .iter()
                .any(|correction| correction.is_empty() || correction.chars().any(|character| character == ',' || character.is_control()))
            {
                return Err(inline_correction_error(
                    word,
                    "each correction must be a non-empty value without commas or control characters",
                ));
            }
        }

        let text = config
            .corrections
            .iter()
            .map(|(word, corrections)| format!("{word},{}", corrections.join(",")))
            .collect::<Vec<_>>()
            .join("\n");
        corpus.extend_from_text(text).map_err(|error| Error::Setting {
            key: String::from("vocabulary.corrections"),
            detail: error.to_string(),
        })?;
    }

    Ok(())
}

fn inline_correction_error(word: &str, detail: &str) -> Error {
    Error::Setting {
        key: String::from("vocabulary.corrections"),
        detail: format!("`{word}`: {detail}"),
    }
}

/// Adds the entries in `text` to `corpus`, blaming `path` for anything unusable.
fn extend(corpus: &mut Corpus, path: &Utf8Path, text: impl Into<Cow<'static, str>>) -> Result<(), Error> {
    let text = text.into();
    corpus
        .extend_from_text(text.clone())
        .map_err(|error| auxiliary_parse_error(path, &text, &error))
}

fn auxiliary_parse_error(path: &Utf8Path, text: &str, error: &cargo_spellotron_engine::WordError) -> Error {
    let line = error
        .entry()
        .and_then(|entry| text.lines().position(|line| line == entry))
        .map_or(String::new(), |line| format!("line {}: ", line + 1));
    let reason = error.reason().unwrap_or(
        // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "Corpus::extend_from_text fails only with corpus entry errors, whose reason is always present, so this fallback is unreachable.")]
        "the file is malformed",
    );

    Error::Config {
        path: path.to_owned(),
        detail: format!("{line}{reason}"),
    }
}

/// What the bundled corpus is called when an entry in it has to be blamed for something.
///
/// It cannot be, since a test asserts the bundled corpus parses, but an error type that carries a
/// path needs one and a made-up file name would send a reader looking for a file.
const BUNDLED_CORRECTIONS: &str = "<bundled corrections>";

/// The words this configuration accepts regardless of what the dictionary says.
fn allowed(config: &Config, base: &Utf8Path, dictionary: &mut Dictionary) -> Result<WordList, Error> {
    let mut allowed = Allowed::new(config)?;

    for path in resolved_paths(&config.word_files, base) {
        let text = fs::read_to_string(&path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.clone(),
            source,
        })?;

        add_word_file(&mut allowed, &path, &text)?;
    }

    add_inline_words(&mut allowed, &config.words)?;

    allowed.accept(dictionary)
}

/// The words a configuration accepts, with the model entries that wait for a parsed dictionary.
#[derive(Debug)]
struct Allowed {
    list: WordList,
    models: Vec<PendingModel>,
}

impl Allowed {
    /// Starts from the configured domain vocabularies.
    fn new(config: &Config) -> Result<Self, Error> {
        let mut list = WordList::new();

        for name in &config.domain_vocabularies {
            let words = builtin::list(name).ok_or_else(|| Error::Setting {
                key: String::from("vocabulary.domain-vocabularies"),
                detail: format!(
                    "`{name}` is not a domain vocabulary; the available vocabularies are {}",
                    builtin::names().join(", ")
                ),
            })?;

            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Every name builtin::list accepts maps to a compile-time vocabulary of one word per line, which always parses, so the error branch is unreachable.")]
            extend_domain_vocabulary(&mut list, words)?;
        }

        Ok(Self { list, models: Vec::new() })
    }

    /// Injects the model entries into `dictionary` and returns the plain words.
    fn accept(self, dictionary: &mut Dictionary) -> Result<WordList, Error> {
        for model in &self.models {
            inherit_model(dictionary, model)?;
        }

        Ok(self.list)
    }
}

/// A word-list entry that accepts a word by inheriting a model word's affixes.
///
/// Written `<word> > <model>`, or `<word> > <model>@<language>` when the model must be pinned to
/// one of several dictionaries that know it. A plain one-word entry has no `>` and is unchanged.
#[derive(Debug, PartialEq, Eq)]
struct ModelEntry<'a> {
    word: &'a str,
    model: &'a str,
    source: Option<&'a str>,
}

/// The model entry `line` holds, if it is one rather than a plain word.
fn model_entry(line: &str) -> Option<ModelEntry<'_>> {
    let (word, spec) = line.split_once('>')?;
    let (model, source) = match spec.split_once('@') {
        Some((model, source)) => (model.trim(), Some(source.trim())),
        None => (spec.trim(), None),
    };

    Some(ModelEntry {
        word: word.trim(),
        model,
        source,
    })
}

/// Adds `text`, a word file, to `allowed`.
///
/// Plain entries keep the word list's own casing rules; model entries are kept for the dictionary
/// so their derived forms are exactly the ones its affix rules generate. Blank lines and `#`
/// comments are ignored, and an entry that cannot be honored names the file and line.
fn add_word_file(allowed: &mut Allowed, path: &Utf8Path, text: &str) -> Result<(), Error> {
    for (number, raw) in text.lines().enumerate() {
        let line = raw.trim();
        // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "An empty trimmed line has no model separator and WordList::insert accepts an empty entry as a no-op, so skipping it here or inserting it leaves the list and dictionary unchanged.")]
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        add_entry(
            allowed,
            line,
            Blame::Line {
                path: path.to_owned(),
                number: number + 1,
            },
        )?;
    }

    Ok(())
}

/// Adds the inline `vocabulary.words` to `allowed`.
fn add_inline_words(allowed: &mut Allowed, words: &[String]) -> Result<(), Error> {
    for word in words {
        add_entry(allowed, word, Blame::Inline(word.clone()))?;
    }

    Ok(())
}

fn add_entry(allowed: &mut Allowed, entry: &str, blame: Blame) -> Result<(), Error> {
    if let Some(entry) = model_entry(entry) {
        allowed.models.push(PendingModel::new(&entry, blame)?);
        return Ok(());
    }

    allowed.list.insert(entry).map_err(|error| {
        blame.error(error.reason().unwrap_or(
            // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "WordList::insert fails only with word-list entry errors, whose reason is always present, so this fallback is unreachable.")]
            "the entry is not a word",
        ))
    })
}

/// Where an accepted-word entry was written, for an error about it.
#[derive(Debug)]
enum Blame {
    Line { path: Utf8PathBuf, number: usize },
    Inline(String),
}

impl Blame {
    fn error(&self, detail: &str) -> Error {
        match self {
            Self::Line { path, number } => Error::Config {
                path: path.clone(),
                detail: format!("line {number}: {detail}"),
            },
            Self::Inline(word) => Error::Setting {
                key: String::from("vocabulary.words"),
                detail: format!("`{word}`: {detail}"),
            },
        }
    }
}

/// A well-formed model entry, kept until the dictionary it consults is parsed.
#[derive(Debug)]
struct PendingModel {
    word: String,
    model: String,
    source: Option<String>,
    blame: Blame,
}

impl PendingModel {
    fn new(entry: &ModelEntry<'_>, blame: Blame) -> Result<Self, Error> {
        let one_token = |value: &str| !value.is_empty() && !value.chars().any(char::is_whitespace);

        if !one_token(entry.word) {
            return Err(blame.error("the accepted word must be one non-whitespace token"));
        }
        if !one_token(entry.model) {
            return Err(blame.error("a model word must be one non-whitespace token after `>`"));
        }
        if entry.source.is_some_and(str::is_empty) {
            return Err(blame.error("the language after `@` must name a configured dictionary"));
        }

        Ok(Self {
            word: entry.word.to_owned(),
            model: entry.model.to_owned(),
            source: entry.source.map(str::to_owned),
            blame,
        })
    }
}

/// Accepts `entry.word` by inheriting `entry.model`'s affixes, blaming the source when it cannot.
fn inherit_model(dictionary: &mut Dictionary, entry: &PendingModel) -> Result<(), Error> {
    let source = entry.source.as_deref();

    match dictionary.accept_inflections_of(&entry.word, &entry.model, source)? {
        Inheritance::Accepted => Ok(()),
        Inheritance::UnknownModel => Err(entry.blame.error(&source.map_or_else(
            || format!("no configured dictionary knows the model word `{}`", entry.model),
            |source| format!("the `{source}` dictionary does not know the model word `{}`", entry.model),
        ))),
        Inheritance::Ambiguous { sources } => Err(entry.blame.error(&format!(
            "the model word `{}` is known by more than one dictionary ({}); choose one with `{} > {}@<language>`",
            entry.model,
            sources.join(", "),
            entry.word,
            entry.model,
        ))),
    }
}

fn extend_domain_vocabulary(list: &mut WordList, words: &str) -> Result<(), Error> {
    list.extend_from_text(words).map_err(|error| Error::Setting {
        key: String::from("vocabulary.domain-vocabularies"),
        detail: error.to_string(),
    })
}

/// Resolves each path against `base`, leaving absolute paths alone.
///
/// Public to the crate because a command that explains a verdict has to look in exactly the files
/// the checker looked in, and resolving them a second time by hand is how the two come to disagree.
pub(crate) fn resolved_paths(paths: &[Utf8PathBuf], base: &Utf8Path) -> Vec<Utf8PathBuf> {
    paths
        .iter()
        .map(|path| {
            if
            // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Joining an absolute path onto any base yields that absolute path, on Unix and on Windows alike.")]
            path.is_absolute() {
                path.clone()
            } else {
                base.join(path)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::{fs, io};

    use camino::Utf8PathBuf;
    use cargo_spellotron_engine::WordList;
    use tempfile::TempDir;

    use super::{build, build_observed, extend_domain_vocabulary};
    use crate::config::Config;
    use crate::{Error, builtin};

    const AFF: &str = "SET UTF-8\n";

    #[test]
    fn an_invalid_bundled_domain_vocabulary_is_a_setting_error() {
        let mut words = WordList::new();

        let error = extend_domain_vocabulary(&mut words, "not one word\n").expect_err("invalid vocabulary");

        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));
    }
    const DIC: &str = "2\nthe\nword\n";

    /// A directory holding a minimal dictionary, so `build` can get past loading it and reach the
    /// settings this module tests.
    fn dictionary_root() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("affix file");
        fs::write(root.join("en_US.dic"), DIC).expect("dictionary file");

        (guard, root)
    }

    fn config_with_corrections(corrections: BTreeMap<String, Vec<String>>, root: &Utf8PathBuf) -> Config {
        Config {
            search_paths: vec![root.clone()],
            use_builtin_english_corrections: false,
            corrections,
            ..Config::default()
        }
    }

    #[test]
    fn an_inline_correction_whose_typo_is_not_one_token_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("a b"), vec![String::from("c")])]), &root);

        let error = build(&config, &root).expect_err("a typo with whitespace is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
        assert!(error.to_string().contains("one non-whitespace token"), "{error}");
    }

    #[test]
    fn an_inline_correction_naming_more_than_one_alternative_with_a_comma_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("recieve"), vec![String::from("re,ceive")])]), &root);

        let error = build(&config, &root).expect_err("a correction with a comma is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
        assert!(error.to_string().contains("without commas or control characters"), "{error}");
    }

    #[test]
    fn an_inline_correction_that_is_only_whitespace_is_still_refused_by_the_corpus() {
        // Whitespace alone passes this module's own check — it is not empty and holds none of the
        // characters it forbids — so this exercises the corpus rejecting it once it trims the field
        // down to nothing, rather than this module catching it itself.
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("recieve"), vec![String::from(" ")])]), &root);

        let error = build(&config, &root).expect_err("a whitespace-only correction is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
    }

    #[test]
    fn an_inline_correction_naming_no_alternative_at_all_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = config_with_corrections(BTreeMap::from([(String::from("recieve"), Vec::new())]), &root);

        let error = build(&config, &root).expect_err("a typo with no correction is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.corrections"),
            "{error}"
        );
        assert!(error.to_string().contains("at least one correction is required"), "{error}");
    }

    #[test]
    fn a_configuration_naming_no_language_at_all_is_rejected() {
        let (_guard, root) = dictionary_root();

        let config = Config {
            languages: Vec::new(),
            ..Config::default()
        };

        let error = super::dictionary_sources(&config, &root).expect_err("no language cannot be resolved");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "dictionary.language"),
            "{error}"
        );
        assert!(error.to_string().contains("at least one language is required"), "{error}");
    }

    #[test]
    fn a_correction_file_whose_entries_do_not_survive_trimming_names_the_file() {
        let (_guard, root) = dictionary_root();
        fs::write(root.join("corrections.csv"), "recieve, \n").expect("correction file");

        let config = Config {
            search_paths: vec![root.clone()],
            use_builtin_english_corrections: false,
            correction_files: vec![Utf8PathBuf::from("corrections.csv")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("a correction that trims to nothing is invalid");

        assert!(error.to_string().contains("corrections.csv"), "{error}");
    }

    #[test]
    fn an_unknown_domain_vocabulary_names_what_is_available_instead() {
        let (_guard, root) = dictionary_root();
        let config = Config {
            search_paths: vec![root.clone()],
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("an unknown domain vocabulary is invalid");

        assert!(
            matches!(&error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"),
            "{error}"
        );
        assert!(error.to_string().contains("not-a-real-vocabulary"), "{error}");
    }

    #[test]
    fn a_word_file_entry_with_internal_whitespace_names_the_file() {
        let (_guard, root) = dictionary_root();
        fs::write(root.join("project.words"), "not one word\n").expect("word file");

        let config = Config {
            search_paths: vec![root.clone()],
            word_files: vec![Utf8PathBuf::from("project.words")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("an entry with whitespace is invalid");

        assert!(error.to_string().contains("project.words"), "{error}");
    }

    #[test]
    fn an_inline_word_with_internal_whitespace_is_rejected() {
        let (_guard, root) = dictionary_root();
        let config = Config {
            search_paths: vec![root.clone()],
            words: vec![String::from("not one word")],
            ..Config::default()
        };

        let error = build(&config, &root).expect_err("an inline word with whitespace is invalid");

        assert!(matches!(&error, Error::Setting { key, .. } if key == "vocabulary.words"), "{error}");
    }

    #[test]
    fn observed_build_covers_every_external_input_class_once() {
        let (_guard, root) = dictionary_root();
        fs::write(root.join("other.aff"), AFF).expect("second affix");
        fs::write(root.join("other.dic"), "1\notherword\n").expect("second dictionary");
        fs::write(root.join("project.words"), "projectword\n").expect("word file");
        fs::write(root.join("corrections.csv"), "wrold,world\n").expect("correction file");
        let config = Config {
            languages: vec![String::from("en_US"), String::from("other")],
            search_paths: vec![root.clone()],
            use_builtin_english_dictionary: false,
            domain_vocabularies: vec![builtin::names()[0].to_owned()],
            word_files: vec![Utf8PathBuf::from("project.words")],
            words: vec![String::from("inlineword")],
            correction_files: vec![Utf8PathBuf::from("corrections.csv")],
            corrections: BTreeMap::from([(String::from("recieve"), vec![String::from("receive")])]),
            ..Config::default()
        };
        let mut observed = Vec::new();

        let checker = build_observed(&config, &root, &mut |path, bytes| {
            observed.push((path.to_owned(), bytes.len()));
        })
        .expect("observed checker");

        assert_eq!(observed.len(), 6, "two dictionaries, a word file, and a correction file");
        assert!(checker.accepts("otherword"));
        assert!(checker.accepts("projectword"));
        assert!(checker.accepts("inlineword"));
        assert_ne!(checker.check("wrold").len(), 0);
        assert_ne!(checker.check("recieve").len(), 0);
    }

    #[test]
    fn observed_build_preserves_input_error_seams() {
        fn observe_nothing(_path: &camino::Utf8Path, _bytes: &[u8]) {}

        let (_guard, root) = dictionary_root();
        let empty = Config {
            languages: Vec::new(),
            ..Config::default()
        };
        let error = build_observed(&empty, &root, &mut observe_nothing).expect_err("languages are required");
        assert!(matches!(error, Error::Setting { key, .. } if key == "dictionary.language"));

        fs::write(root.join("invalid.words"), [0xff]).expect("invalid UTF-8");
        let invalid = Config {
            search_paths: vec![root.clone()],
            word_files: vec![Utf8PathBuf::from("invalid.words")],
            ..Config::default()
        };
        let error = build_observed(&invalid, &root, &mut observe_nothing).expect_err("invalid UTF-8 is rejected");
        assert!(matches!(error, Error::Io { source, .. } if source.kind() == io::ErrorKind::InvalidData));

        fs::write(root.join("invalid.words"), "not one word\n").expect("malformed word file");
        let error = build_observed(&invalid, &root, &mut observe_nothing).expect_err("malformed word file");
        assert!(matches!(error, Error::Config { path, .. } if path.ends_with("invalid.words")));

        fs::write(root.join("invalid.corrections"), "wrold, \n").expect("malformed corrections");
        let invalid_corrections = Config {
            search_paths: vec![root.clone()],
            use_builtin_english_corrections: false,
            correction_files: vec![Utf8PathBuf::from("invalid.corrections")],
            ..Config::default()
        };
        let error = build_observed(&invalid_corrections, &root, &mut observe_nothing).expect_err("malformed correction file");
        assert!(matches!(error, Error::Config { path, .. } if path.ends_with("invalid.corrections")));

        let missing = Config {
            search_paths: vec![root.clone()],
            word_files: vec![Utf8PathBuf::from("missing.words")],
            ..Config::default()
        };
        let error = build_observed(&missing, &root, &mut observe_nothing).expect_err("missing word file");
        assert!(matches!(error, Error::Io { source, .. } if source.kind() == io::ErrorKind::NotFound));

        let unknown = Config {
            search_paths: vec![root.clone()],
            domain_vocabularies: vec![String::from("not-a-real-vocabulary")],
            ..Config::default()
        };
        let error = build_observed(&unknown, &root, &mut observe_nothing).expect_err("unknown vocabulary");
        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.domain-vocabularies"));

        let invalid_word = Config {
            search_paths: vec![root.clone()],
            words: vec![String::from("not one word")],
            ..Config::default()
        };
        let error = build_observed(&invalid_word, &root, &mut observe_nothing).expect_err("invalid inline word");
        assert!(matches!(error, Error::Setting { key, .. } if key == "vocabulary.words"));

        fs::write(root.join("en_US.dic"), [0xff]).expect("invalid UTF-8 dictionary");
        let unreadable_dictionary = Config {
            search_paths: vec![root.clone()],
            ..Config::default()
        };
        let error = build_observed(&unreadable_dictionary, &root, &mut observe_nothing).expect_err("invalid dictionary text");
        assert!(
            matches!(&error, Error::Io { path, source, .. } if path.ends_with("en_US.dic") && source.kind() == io::ErrorKind::InvalidData),
            "{error:?}"
        );
    }
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    #[test]
    fn inline_corrections_validate_each_alternative_and_keep_entries_separate() {
        for (word, alternatives, detail) in [
            ("", vec!["word"], "the typo must be one non-whitespace token"),
            ("bad,word", vec!["word"], "the typo must be one non-whitespace token"),
            (
                "typo",
                vec!["word", ""],
                "each correction must be a non-empty value without commas or control characters",
            ),
            (
                "typo",
                vec!["word", "bad\nword"],
                "each correction must be a non-empty value without commas or control characters",
            ),
            (
                "typo",
                vec!["the\r::error::forged"],
                "each correction must be a non-empty value without commas or control characters",
            ),
            ("ty\u{1b}po", vec!["word"], "the typo must be one non-whitespace token"),
        ] {
            let config = Config {
                corrections: [(word.to_owned(), alternatives.into_iter().map(str::to_owned).collect())].into(),
                ..Config::default()
            };
            let error = extend_inline_corrections(&config, &mut Corpus::new()).unwrap_err();
            assert!(
                matches!(error, Error::Setting { key, detail: actual } if key == "vocabulary.corrections" && actual == format!("`{word}`: {detail}"))
            );
        }
        let config = Config {
            corrections: [
                (String::from("firsttypo"), vec![String::from("first")]),
                (String::from("secondtypo"), vec![String::from("second")]),
            ]
            .into(),
            ..Config::default()
        };
        let mut corpus = Corpus::new();
        extend_inline_corrections(&config, &mut corpus).unwrap();
        assert_eq!(corpus.corrections("firsttypo"), Some(vec![String::from("first")]));
        assert_eq!(corpus.corrections("secondtypo"), Some(vec![String::from("second")]));
    }

    #[test]
    fn bundled_corrections_match_parsing_every_bundled_source_afresh() {
        let entries = |corpus: &Corpus| {
            corpus
                .iter()
                .map(|(typo, fixes)| (typo.to_owned(), fixes.to_owned()))
                .collect::<Vec<_>>()
        };
        let sorted = |mut entries: Vec<(String, String)>| {
            entries.sort_unstable();
            entries
        };
        for config in [
            Config::default(),
            Config {
                languages: vec![String::from("en_GB")],
                ..Config::default()
            },
            Config {
                use_builtin_english_corrections: false,
                ..Config::default()
            },
        ] {
            let mut afresh = Corpus::new();
            if let Some(locales) = builtin::english_correction_locales(&config) {
                afresh.extend_from_text(builtin::CORRECTIONS).unwrap();
                if let Some(regional) = corrections::regional_corrections(&locales) {
                    afresh.extend_from_text(regional).unwrap();
                }
            }
            assert_eq!(sorted(entries(&bundled_corrections(&config).unwrap())), sorted(entries(&afresh)));
            assert_eq!(
                sorted(entries(&bundled_corrections(&config).unwrap())),
                sorted(entries(&afresh)),
                "the remembered corpus answers the same"
            );
        }
        assert!(!VALIDATED_CORRECTIONS.clone().is_empty());
    }

    #[test]
    fn invalid_model_and_language_are_blamed_before_dictionary_lookup() {
        for (line, detail) in [
            ("newword > ", "a model word must be one non-whitespace token after `>`"),
            ("newword > two words", "a model word must be one non-whitespace token after `>`"),
            ("newword > model@", "the language after `@` must name a configured dictionary"),
        ] {
            let entry = model_entry(line).unwrap();
            let error = PendingModel::new(&entry, Blame::Inline(String::from(line))).unwrap_err();
            assert!(matches!(error, Error::Setting { key, detail: actual }
                if key == "vocabulary.words" && actual == format!("`{line}`: {detail}")));
        }
        let mut malformed = Dictionary::new("SET UTF-8\nFLAG long\n", "1\nmodel/AB\n").unwrap();
        let model = PendingModel::new(&model_entry("brand/XY > model").unwrap(), Blame::Inline(String::from("brand"))).unwrap();
        let error = inherit_model(&mut malformed, &model).unwrap_err();
        assert!(error.to_string().contains("brand/XY"));
        let mut dictionary = Dictionary::new("SET UTF-8\n", "1\nmodel\n").unwrap();
        let model = PendingModel::new(&model_entry("newword > missing").unwrap(), Blame::Inline(String::from("newword"))).unwrap();
        assert!(inherit_model(&mut dictionary, &model).is_err());
    }

    fn fixture_config(directory: &str, language: &str) -> Config {
        Config {
            languages: vec![String::from(language)],
            search_paths: vec![
                Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/services")
                    .join(directory),
            ],
            use_builtin_english_dictionary: false,
            use_builtin_english_corrections: false,
            use_system_dictionaries: false,
            ..Config::default()
        }
    }

    #[test]
    fn a_malformed_dictionary_fails_both_builds() {
        let config = fixture_config("malformed", "broken");
        let base = Utf8Path::new(env!("CARGO_MANIFEST_DIR"));

        assert!(matches!(build(&config, base), Err(Error::Engine(_))));
        assert!(matches!(build_observed(&config, base, &mut |_, _| {}), Err(Error::Engine(_))));
    }

    #[test]
    fn an_observed_build_validates_inline_corrections() {
        let config = Config {
            corrections: [(String::from("a b"), vec![String::from("c")])].into(),
            ..fixture_config("dictionaries", "tiny")
        };

        assert!(matches!(
            build_observed(&config, Utf8Path::new(env!("CARGO_MANIFEST_DIR")), &mut |_, _| {}),
            Err(Error::Setting { key, detail })
                if key == "vocabulary.corrections" && detail == "`a b`: the typo must be one non-whitespace token"
        ));
    }

    #[test]
    fn an_inline_word_with_a_model_inherits_from_the_dictionary() {
        let mut dictionary = Dictionary::new("SET UTF-8\n", "1\nmodel\n").expect("the affix and word data are well formed");
        let mut allowed = Allowed::new(&Config::default()).expect("the default configuration names no domain vocabulary");

        add_inline_words(&mut allowed, &[String::from("newword > model")]).expect("the entry is well formed");
        allowed.accept(&mut dictionary).expect("the model word is in the dictionary");
        assert!(dictionary.check("newword"));

        let mut allowed = Allowed::new(&Config::default()).expect("the default configuration names no domain vocabulary");
        add_inline_words(&mut allowed, &[String::from("newword > missing")]).expect("the entry is well formed");
        let error = allowed.accept(&mut dictionary).expect_err("the model word is unknown");
        assert!(matches!(
            error,
            Error::Setting { key, detail }
                if key == "vocabulary.words" && detail == "`newword > missing`: no configured dictionary knows the model word `missing`"
        ));
    }

    #[test]
    fn malformed_project_words_and_corrections_fail_before_any_dictionary_is_parsed() {
        let temp = tempfile::TempDir::new().expect("a temporary directory can be created");
        let root = Utf8Path::from_path(temp.path()).expect("the temporary directory path is UTF-8");
        fs::write(root.join("words.txt"), "fine\nnew > two words\n").expect("the temporary directory is writable");
        fs::write(root.join("fixes.txt"), "teh\n").expect("the temporary directory is writable");
        let base = Utf8Path::new(env!("CARGO_MANIFEST_DIR"));
        let broken = fixture_config("malformed", "broken");
        let read = |config: &Config| read_inputs(config, base, &mut |_, _| {});

        let inputs = read(&broken).expect("reading a dictionary does not parse it");
        assert!(matches!(build_from(&broken, inputs), Err(Error::Engine(_))));

        let words = Config {
            word_files: vec![root.join("words.txt")],
            ..broken.clone()
        };
        assert!(matches!(read(&words), Err(Error::Config { detail, .. })
            if detail == "line 2: a model word must be one non-whitespace token after `>`"));

        let corrections = Config {
            correction_files: vec![root.join("fixes.txt")],
            ..broken.clone()
        };
        assert!(matches!(read(&corrections), Err(Error::Config { path, .. }) if path == root.join("fixes.txt")));

        let inline = Config {
            corrections: [(String::from("a b"), vec![String::from("c")])].into(),
            ..broken
        };
        assert!(matches!(read(&inline), Err(Error::Setting { key, .. }) if key == "vocabulary.corrections"));
    }
}
