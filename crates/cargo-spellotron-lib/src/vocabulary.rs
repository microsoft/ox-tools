// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Whole-tree word counts used to find spelling variants.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::OnceLock;

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Language, Tokenizer};
use compact_str::CompactString;
use rustc_hash::FxHashMap;

use crate::config::Config;
use crate::profile::{Profile, Resolved};
use crate::run::{self, MAX_JOBS};
use crate::variants::Variants;
use crate::{Error, findings_cache};

/// Where a word was first met, so that a finding about the rest of the tree can point at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The file the word was first seen in.
    pub path: Utf8PathBuf,

    /// The line it was on, counting from one.
    pub line: usize,
}

/// How often the project uses a word, and where it first said it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Usage {
    /// How many times the word appears in the files that were counted.
    pub count: usize,

    /// The first place it appears, in the order the files were counted.
    pub first: Origin,
}

pub(crate) type WordCounts = FxHashMap<CompactString, Usage>;

/// How often the project uses each of the words it uses.
///
/// Counted over lowercase forms, because `Checker`, `checker`, and `CHECKER` in a constant are the
/// same term as far as "does this project use this word" is concerned. Capitalization is somebody
/// else's check.
#[derive(Debug, Default, Clone)]
pub struct Vocabulary {
    counts: WordCounts,
    /// Which spelling wins, where the project uses two.
    variants: Variants,
    cache_fingerprint: OnceLock<[u8; 32]>,
}

impl Vocabulary {
    /// Counts every word the checks of `files` observe, on `jobs` threads, judging them by what
    /// `config` asks for.
    ///
    /// The settings are taken as a whole rather than as three numbers because they always travel
    /// together, and because the variant-spelling table is built here too: it is a second reading
    /// of the same counts, and computing it twice is how the two would come to disagree.
    ///
    /// Unreadable files are skipped rather than reported: the check pass reads the same list and
    /// says so there, and one warning per file is enough.
    // #[gamma::skip(parameter.default_shadow, tag = "performance-only", reason = "run::tally counts sequentially for fewer than two jobs and otherwise merges per-worker counts by summing them and keeping the lexicographically earliest origin, so the counts are identical for every job count; only the parallelism changes.")]
    #[must_use]
    pub fn collect(profile: &dyn Profile, files: &[Utf8PathBuf], jobs: usize, config: &Config) -> Self {
        // #[gamma::skip(expr.increment, tag = "performance-only", reason = "run::tally counts sequentially for fewer than two jobs and otherwise merges per-worker counts by summing them and keeping the lexicographically earliest origin, so the counts are identical for every job count; only the parallelism changes.")]
        let counts = run::tally(profile, files, jobs.min(MAX_JOBS));

        let mut vocabulary = Self {
            counts,
            variants: Variants::default(),
            cache_fingerprint: OnceLock::new(),
        };

        if config.report_english_variants {
            vocabulary.variants = Variants::new(&vocabulary);
        }

        vocabulary
    }

    /// Which of two spellings of a word this project has settled on.
    ///
    /// Empty unless the run asked for the check, since working it out means grouping every word the
    /// project uses and nobody should pay for an answer they did not ask for.
    #[must_use]
    pub(crate) const fn variants(&self) -> &Variants {
        &self.variants
    }

    /// How often the project writes `word`, in any casing.
    #[must_use]
    pub(crate) fn count(&self, word: &str) -> usize {
        self.usage(word).map_or(0, |usage| usage.count)
    }

    /// How often the project writes `word`, and where it first did.
    #[must_use]
    pub(crate) fn usage(&self, word: &str) -> Option<&Usage> {
        self.counts.get(normalized(word).as_ref())
    }

    /// Every word the project writes, keyed by its lowercase form.
    ///
    /// Exposed so that suggestion ranking and variant-spelling detection read this table rather
    /// than walk the tree again to build their own copy of it.
    #[must_use]
    pub(crate) const fn usages(&self) -> &WordCounts {
        &self.counts
    }

    pub(crate) fn cache_fingerprint(&self) -> [u8; 32] {
        *self.cache_fingerprint.get_or_init(|| findings_cache::vocabulary_fingerprint(self))
    }

    /// Builds a vocabulary from pre-accumulated word counts, resolving variants.
    ///
    /// The counts must already be in lowercase-normalized form. This is the second half of the
    /// fused pipeline: the checking pass tallied words into per-file or per-worker tables, the
    /// caller merged them, and this constructor finishes the job by computing which spelling the
    /// project prefers.
    pub(crate) fn from_counts(counts: WordCounts) -> Self {
        let mut vocabulary = Self {
            counts,
            variants: Variants::default(),
            cache_fingerprint: OnceLock::new(),
        };
        vocabulary.variants = Variants::new(&vocabulary);
        vocabulary
    }
}

/// Accumulates word occurrences observed during a checking pass.
///
/// One of these lives per worker thread. After all files are checked the caller merges every
/// worker's tally into a single [`Vocabulary`] via [`merge_tallies`].
#[derive(Debug, Default)]
pub(crate) struct WordTally {
    counts: WordCounts,
    normalizer: Normalizer,
}

impl WordTally {
    /// Records one word occurrence from the file at `path`.
    pub(crate) fn observe(&mut self, word: &str, offset: usize, path: &Utf8Path, lines: &mut TallyLines<'_>) {
        let key = self.normalizer.normalize(word);

        if let Some(usage) = self.counts.get_mut(key.as_ref()) {
            usage.count += 1;
        } else {
            let _previous = self.counts.insert(
                CompactString::new(key.as_ref()),
                Usage {
                    count: 1,
                    first: Origin {
                        path: path.to_owned(),
                        line: lines.line_of(offset),
                    },
                },
            );
        }
    }

    /// Takes the accumulated counts out, leaving the tally empty but its normalizer cache intact
    /// for the next file.
    pub(crate) fn take_counts(&mut self) -> WordCounts {
        core::mem::take(&mut self.counts)
    }
}

/// Tracks line numbers for word occurrences, counting forward from the last question.
///
/// Identical to the private `Lines` struct but public to the crate so the fused pipeline can use
/// it. A separate name avoids confusion with `LineIndex` in the report module.
pub(crate) struct TallyLines<'a> {
    source: &'a str,
    at: usize,
    line: usize,
}

impl<'a> TallyLines<'a> {
    pub(crate) const fn new(source: &'a str) -> Self {
        Self { source, at: 0, line: 1 }
    }

    pub(crate) fn line_of(&mut self, offset: usize) -> usize {
        if
        // #[gamma::skip(relational.lt_to_le, cond.always_true, tag = "equivalent", reason = "Resetting the cursor when it is not ahead of the offset recounts the newlines before the offset from the start of the source, which yields the same line; only redundant work changes.")]
        offset < self.at {
            self.at = 0;
            self.line = 1;
        }

        let Some(between) = self.source.get(self.at..offset) else {
            return self.line;
        };

        self.line += between.bytes().filter(|byte| *byte == b'\n').count();
        self.at = offset;

        self.line
    }
}

/// Merges several per-worker tallies into a single count table.
///
/// The merge rule matches [`merge`]: the origin from the earlier path wins, so the place a reader
/// is pointed at is a property of the tree rather than of which thread reached the word first.
pub(crate) fn merge_tallies(tables: impl IntoIterator<Item = WordCounts>) -> WordCounts {
    let mut total = WordCounts::default();
    for table in tables {
        merge(&mut total, table);
    }
    total
}

/// Calls `visit` with every word of `source` that a check would look the word up for.
///
/// Lists the words `--list-words` prints. Directives are deliberately not applied: the listing
/// answers which words the file contains, not which of them a check would report.
///
/// # Errors
///
/// Fails if the checker for these settings cannot be built.
pub(crate) fn walk(resolved: &Resolved, language: Language, source: &str, visit: &mut dyn FnMut(&str)) -> Result<(), Error> {
    let policy = resolved.checker()?.policy();
    // Built here rather than borrowed from the checker, which has no way to lend it. It is
    // configured the one way `crate::engine` configures it.
    let tokenizer = Tokenizer::new().with_split_identifiers(resolved.config.split_identifiers);
    let mut segments = Vec::new();
    let mut tokens = Vec::new();

    cargo_spellotron_engine::extract_into(language, source, &mut segments);

    for segment in &segments {
        if !resolved.config.checks(segment.kind()) {
            continue;
        }

        let text = segment.text(source).unwrap_or_default();

        // Cleared rather than reused, because tokenizing appends: a buffer carried from the
        // previous segment would hand every word of it over a second time.
        tokens.clear();
        tokenizer.tokenize_into(text, segment.span().start, &mut tokens);

        for word in &tokens {
            if policy.admits(word) {
                visit(word.text());
            }
        }
    }

    Ok(())
}

const NORMALIZATION_CACHE_LIMIT: usize = 256;

/// A small worker-local cache for tokens whose lowercase form differs from their source spelling.
#[derive(Debug, Default)]
struct Normalizer {
    cached: FxHashMap<CompactString, CompactString>,
    order: VecDeque<CompactString>,
    created: usize,
}

impl Normalizer {
    fn normalize<'a>(&'a mut self, word: &'a str) -> Cow<'a, str> {
        if is_normalized(word) {
            return Cow::Borrowed(word);
        }

        if self.cached.contains_key(word) {
            return Cow::Borrowed(self.cached.get(word).map_or(word, CompactString::as_str));
        }

        if self.cached.len() >= NORMALIZATION_CACHE_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            let _removed = self.cached.remove(&oldest);
        }

        let mut lowered = CompactString::default();
        lowered.extend(word.chars().flat_map(char::to_lowercase));
        self.created += 1;
        self.order.push_back(CompactString::new(word));
        let _previous = self.cached.insert(CompactString::new(word), lowered);

        Cow::Borrowed(self.cached.get(word).map_or(word, CompactString::as_str))
    }
}

fn normalized(word: &str) -> Cow<'_, str> {
    if
    // #[gamma::skip(cond.always_false, call_result.default, call.replace_with_default, tag = "performance-only", reason = "Lowercasing a word that is already lowercase returns the same text; skipping the check only allocates an owned copy.")]
    is_normalized(word) {
        Cow::Borrowed(word)
    } else {
        Cow::Owned(word.to_lowercase())
    }
}

fn is_normalized(word: &str) -> bool {
    word.chars().all(|character| {
        let mut lowered = character.to_lowercase();
        // #[gamma::skip(logical.and_remove_right, tag = "equivalent", reason = "U+0130 is the only character whose lowercase form has more than one character, and that form starts with `i`, not with U+0130, so the first comparison already rejects it.")]
        lowered.next() == Some(character) && lowered.next().is_none()
    })
}

/// Adds one thread's counts to the run's.
///
/// Where both tables hold a word, the origin from the earlier path is kept, so that the place a
/// reader is pointed at is a property of the tree rather than of which thread reached it first.
pub(crate) fn merge(total: &mut WordCounts, mine: WordCounts) {
    for (word, usage) in mine {
        let _held = total
            .entry(word)
            .and_modify(|held| {
                held.count += usage.count;

                if
                // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "Each table is counted from whole files, so two origins with the same path come from the same file and name the same first line.")]
                usage.first.path < held.first.path {
                    held.first = usage.first.clone();
                }
            })
            .or_insert(usage);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::Arc;

    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{Dictionary, Language, Policy, WordChecker, WordList};
    use compact_str::CompactString;
    use rustc_hash::FxHashMap;
    use tempfile::TempDir;

    use super::{NORMALIZATION_CACHE_LIMIT, Normalizer, Origin, Usage, Vocabulary, WordCounts, merge, walk};
    use crate::Error;
    use crate::config::Config;
    use crate::profile::{Fixed, Profile, Resolved};

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "2\nthe\nword\n";

    fn settings() -> Config {
        Config::default()
    }

    fn profile() -> Fixed {
        let dictionary = Dictionary::new(AFF, DIC).expect("a dictionary");

        Fixed::new(Config::default(), WordChecker::new(dictionary, Policy::default()))
    }

    /// A tree of plain text files, named and written as given.
    fn tree(files: &[(&str, &str)]) -> (TempDir, Vec<Utf8PathBuf>) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        let paths = files
            .iter()
            .map(|(name, text)| {
                let path = root.join(name);

                fs::write(&path, text).expect("written");

                path
            })
            .collect();

        (guard, paths)
    }

    #[test]
    fn the_spellings_of_one_word_are_worked_out_only_when_the_run_asks_for_them() {
        let (_guard, files) = tree(&[("a.txt", "catalog catalog catalogue the\n")]);
        let asking = Config {
            report_english_variants: true,
            ..settings()
        };

        let counted = Vocabulary::collect(&profile(), &files, 1, &asking);

        assert_eq!(
            counted.variants().preferred("catalogue").map(|preferred| preferred.word.as_str()),
            Some("catalog")
        );

        let quiet = Vocabulary::collect(&profile(), &files, 1, &settings());

        assert!(quiet.variants().is_empty(), "nobody pays for an answer they did not ask for");
    }

    #[test]
    fn merging_two_threads_keeps_the_place_the_tree_writes_a_word_first() {
        let origin = |name: &str, line: usize| Origin {
            path: Utf8PathBuf::from(name),
            line,
        };

        let mut total: WordCounts = FxHashMap::from_iter([(
            CompactString::new("alpha"),
            Usage {
                count: 2,
                first: origin("b.txt", 7),
            },
        )]);

        merge(
            &mut total,
            FxHashMap::from_iter([
                (
                    CompactString::new("alpha"),
                    Usage {
                        count: 3,
                        first: origin("a.txt", 1),
                    },
                ),
                (
                    CompactString::new("beta"),
                    Usage {
                        count: 1,
                        first: origin("c.txt", 4),
                    },
                ),
            ]),
        );

        let alpha = total.get("alpha").expect("the word both tables hold");

        assert_eq!(alpha.count, 5, "the counts add up");
        assert_eq!(alpha.first, origin("a.txt", 1), "the earlier path wins");
        assert_eq!(total.get("beta").map(|usage| usage.count), Some(1));

        merge(
            &mut total,
            FxHashMap::from_iter([(
                CompactString::new("alpha"),
                Usage {
                    count: 1,
                    first: origin("z.txt", 9),
                },
            )]),
        );

        assert_eq!(
            total.get("alpha").expect("still there").first,
            origin("a.txt", 1),
            "a later path does not displace it"
        );
    }

    #[test]
    fn a_word_is_counted_once_however_many_segments_come_after_it() {
        let (_guard, files) = tree(&[("a.md", "# checker\n\nchecker beta\n\ngamma delta\n")]);
        let vocabulary = Vocabulary::collect(&profile(), &files, 1, &settings());

        assert_eq!(
            vocabulary.count("checker"),
            2,
            "the heading and the paragraph, not once per segment after"
        );
        assert_eq!(vocabulary.count("beta"), 1);
        assert_eq!(vocabulary.count("gamma"), 1);
    }

    #[test]
    fn a_word_the_project_allows_is_still_a_word_the_project_writes() {
        let mut allowed = WordList::new();

        allowed.insert("zorblat").expect("a word");

        let dictionary = Dictionary::new(AFF, DIC).expect("a dictionary");
        let policy = Policy::builder().allowed_words(allowed).build();
        let profile = Fixed::new(Config::default(), WordChecker::new(dictionary, policy));
        let (_guard, files) = tree(&[("a.txt", "zorblat zorblat beta\n")]);
        let vocabulary = Vocabulary::collect(&profile, &files, 1, &settings());

        assert_eq!(vocabulary.count("zorblat"), 2, "a project's own term is the project's vocabulary");
        assert_eq!(vocabulary.count("beta"), 1);
    }

    #[test]
    fn a_word_is_counted_once_for_every_time_the_project_writes_it() {
        let (_guard, files) = tree(&[("a.txt", "checker checker\n"), ("b.txt", "Checker Checker\n")]);
        let vocabulary = Vocabulary::collect(&profile(), &files, 1, &settings());

        assert_eq!(vocabulary.count("checker"), 4, "casing is not a different word");
        assert_eq!(vocabulary.count("CHECKER"), 4);
        assert_eq!(vocabulary.count("absent"), 0);
        assert_eq!(vocabulary.usages().len(), 1);
        assert!(vocabulary.usages().keys().all(|word| !word.is_heap_allocated()));
    }

    #[test]
    fn vocabulary_counting_honors_syntax_rules() {
        let config = Config {
            syntax: BTreeMap::from([
                (String::from("**/*.inc"), String::from("rust")),
                (String::from("**/*.rs"), String::from("text")),
            ]),
            ..settings()
        };
        let dictionary = Dictionary::new(AFF, DIC).expect("dictionary");
        let profile = Fixed::new(config.clone(), WordChecker::new(dictionary, Policy::default()));
        let (_guard, files) = tree(&[("header.inc", "let hiddenword = 1;\n"), ("mapped.rs", "let visibleword = 1;\n")]);

        let vocabulary = Vocabulary::collect(&profile, &files, 1, &config);

        assert_eq!(vocabulary.count("hiddenword"), 0);
        assert_eq!(vocabulary.count("visibleword"), 1);
    }

    #[test]
    fn the_tree_is_counted_the_same_however_many_threads_read_it() {
        let files: Vec<(String, String)> = (0..8).map(|n| (format!("f{n}.txt"), String::from("alpha beta\n"))).collect();
        let listed: Vec<(&str, &str)> = files.iter().map(|(name, text)| (name.as_str(), text.as_str())).collect();
        let (_guard, paths) = tree(&listed);

        let sequential = Vocabulary::collect(&profile(), &paths, 1, &settings());
        let parallel = Vocabulary::collect(&profile(), &paths, 4, &settings());

        assert_eq!(sequential.usages(), parallel.usages());
        assert_eq!(parallel.count("alpha"), 8);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_passed_over_rather_than_abandoning_the_count() {
        let (_guard, mut files) = tree(&[("a.txt", "alpha\n")]);

        files.push(Utf8PathBuf::from("/nonexistent/nowhere.txt"));

        let vocabulary = Vocabulary::collect(&profile(), &files, 1, &settings());

        assert_eq!(vocabulary.count("alpha"), 1);
    }

    #[test]
    fn a_file_whose_settings_do_not_resolve_is_passed_over() {
        /// A profile that refuses every path, as one with an unreadable word list would.
        struct Refusing;

        #[cfg_attr(coverage_nightly, coverage(off))]
        impl Profile for Refusing {
            fn for_path(&self, path: &Utf8Path) -> Result<Arc<Resolved>, Error> {
                Err(Error::Setting {
                    key: String::from("vocabulary.word-files"),
                    detail: format!("no settings for {path}"),
                })
            }

            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }

        let (_guard, files) = tree(&[("a.txt", "alpha\n")]);
        let vocabulary = Vocabulary::collect(&Refusing, &files, 1, &settings());

        assert!(vocabulary.usages().is_empty());
    }

    #[test]
    fn repeated_mixed_case_tokens_are_lowercased_once_per_worker_cache() {
        let mut normalizer = Normalizer::default();

        assert_eq!(normalizer.normalize("Checker"), "checker");
        assert_eq!(normalizer.normalize("Checker"), "checker");
        assert_eq!(normalizer.normalize("checker"), "checker");

        assert_eq!(normalizer.created, 1);
        assert!(normalizer.cached.keys().all(|word| !word.is_heap_allocated()));
        assert!(normalizer.cached.values().all(|word| !word.is_heap_allocated()));
        assert!(normalizer.order.iter().all(|word| !word.is_heap_allocated()));
    }

    #[test]
    fn the_normalization_cache_is_bounded() {
        let mut normalizer = Normalizer::default();

        for index in 0..NORMALIZATION_CACHE_LIMIT * 2 {
            let word = format!("Token{index}");
            let _normalized = normalizer.normalize(&word);
        }

        assert_eq!(normalizer.cached.len(), NORMALIZATION_CACHE_LIMIT);
        assert_eq!(normalizer.order.len(), NORMALIZATION_CACHE_LIMIT);
    }

    #[test]
    fn walking_a_file_visits_the_words_a_check_would_look_up() {
        let resolved = profile().for_path(Utf8Path::new("a.txt")).expect("resolved");
        let mut seen = Vec::new();

        walk(&resolved, Language::PlainText, "the word\n", &mut |word| seen.push(word.to_owned())).expect("the checker builds");

        assert_eq!(seen, ["the", "word"]);
    }

    #[test]
    fn walking_several_segments_visits_each_word_once() {
        let resolved = profile().for_path(Utf8Path::new("a.rs")).expect("resolved");
        let source = "// the\nfn x() {}\n// word\n";
        let mut seen = Vec::new();

        walk(&resolved, Language::Rust, source, &mut |word| seen.push(word.to_owned())).expect("the checker builds");

        assert_eq!(seen, ["the", "word"]);
    }

    #[test]
    fn walking_with_a_dictionary_that_cannot_be_built_fails() {
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services/malformed");
        let mut layers = crate::config::Layers::new();
        layers.push(
            crate::config::Source::CommandLine,
            toml::from_str(
                "[dictionary]\nlanguage = ['broken']\nsearch-paths = ['.']\nuse-builtin-english-dictionary = false\n\
                 [vocabulary]\nuse-builtin-english-corrections = false\n",
            )
            .expect("literal layer parses"),
        );
        let profile = crate::profile::Layered::new(&layers, root).expect("the settings are valid");
        let resolved = profile.for_path(Utf8Path::new("a.txt")).expect("resolved");

        let error = walk(&resolved, Language::PlainText, "the word\n", &mut |_word| {}).expect_err("the dictionary is malformed");

        assert!(
            matches!(&error, Error::Shared(inner) if matches!(**inner, Error::Engine(_))),
            "{error:?}"
        );
    }
}

#[cfg(test)]
mod service_regressions {
    use super::*;

    #[test]
    fn line_cursors_handle_newline_offsets_repeated_queries_and_rewinds() {
        let source = "one\ntwo\nthree\n";
        let mut tally = TallyLines::new(source);
        for (offset, line) in [(0, 1), (3, 1), (4, 2), (7, 2), (8, 3), (8, 3), (4, 2), (0, 1), (source.len(), 4)] {
            assert_eq!(tally.line_of(offset), line);
        }
        let mut tally = TallyLines::new("\nword\nother");
        for (offset, line) in [(1, 2), (6, 3), (1, 2), (0, 1), (1, 2), (100, 2)] {
            assert_eq!(tally.line_of(offset), line, "offset {offset}");
        }
    }

    #[test]
    fn a_tallied_word_records_the_line_its_offset_falls_on() {
        let mut tally = WordTally::default();
        let mut lines = TallyLines::new("one\n\u{e4}");

        tally.observe("\u{e4}", 4, Utf8Path::new("notes.txt"), &mut lines);

        assert_eq!(
            tally.take_counts().remove("\u{e4}"),
            Some(Usage {
                count: 1,
                first: Origin {
                    path: Utf8PathBuf::from("notes.txt"),
                    line: 2,
                },
            })
        );
    }

    #[test]
    fn walking_words_for_a_lookup_leaves_out_the_allowed_list() {
        let mut allowed = cargo_spellotron_engine::WordList::new();
        allowed.insert("zorblat").expect("a lowercase ASCII word is a valid list entry");
        let checker = cargo_spellotron_engine::WordChecker::new(
            cargo_spellotron_engine::Dictionary::new("SET UTF-8\n", "1\nword\n").expect("the affix and word data are well formed"),
            cargo_spellotron_engine::Policy::builder().allowed_words(allowed).build(),
        );
        let resolved = crate::profile::Fixed::new(Config::default(), checker)
            .for_path(Utf8Path::new("a.txt"))
            .expect("a fixed profile resolves every path");
        let mut seen = Vec::new();

        walk(&resolved, Language::PlainText, "zorblat word\n", &mut |word| {
            seen.push(word.to_owned());
        })
        .expect("the checker is built");

        assert_eq!(seen, ["word"]);
    }
    #[test]
    fn zero_single_and_multiple_workers_count_the_same_immutable_inputs() {
        let config = Config::default();
        let checker = cargo_spellotron_engine::WordChecker::new(
            cargo_spellotron_engine::Dictionary::new("SET UTF-8\n", "1\nword\n").unwrap(),
            config.policy_with_allowed(cargo_spellotron_engine::WordList::new()),
        );
        let profile = crate::profile::Fixed::new(config.clone(), checker);
        let root = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/services");
        let files = [root.join("first.txt"), root.join("second.txt")];
        for jobs in [0, 1, 2, MAX_JOBS + 1] {
            let vocabulary = Vocabulary::collect(&profile, &files, jobs, &config);
            assert_eq!(vocabulary.count("word"), 3, "jobs={jobs}");
            assert_eq!(vocabulary.usage("other").unwrap().first.line, 3);
            assert_eq!(vocabulary.usage("other").unwrap().first.path, files[0]);
        }
        for jobs in [0, usize::MAX] {
            assert_eq!(Vocabulary::collect(&profile, &files, jobs, &config).count("word"), 3, "jobs={jobs}");
        }
    }
}
