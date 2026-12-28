// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[cfg(not(all(loom, feature = "loom")))]
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, PoisonError, Weak};
#[cfg(not(all(loom, feature = "loom")))]
use std::sync::{Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use compact_str::CompactString;
#[cfg(all(loom, feature = "loom"))]
use loom::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(loom, feature = "loom"))]
use loom::sync::{Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use rustc_hash::FxHashMap;

use crate::checker::{check_document_impl, check_document_into_impl, check_document_segments_into_impl};
use crate::{
    CheckOptions, CheckScratch, Corpus, Diagnostic, Dictionary, Document, Misspelling, Policy, Segment, SegmentKind, Span, Tokenizer,
    Verdict, Word,
};

/// A spelling engine composed from dictionaries, policy, tokenization, and corrections.
///
/// # Poison recovery
///
/// The internal suggestion cache uses a `Mutex` and recovers from poisoning: if a panic occurs
/// during suggestion computation, the lock is recovered via `PoisonError::into_inner` and the
/// partial entry is discarded. This is safe because the cache is write-idempotent — the same word
/// always produces the same suggestions from the immutable dictionary — and no partial result is
/// ever stored, so a later caller never observes stale or partial state.
///
/// ```
/// # use cargo_spellotron_engine::{WordChecker, Corpus, Dictionary, Policy, Span, Tokenizer};
/// # fn main() -> Result<(), cargo_spellotron_engine::WordError> {
/// let dictionary = Dictionary::new("SET UTF-8\n", "4\nthe\nparser\nreads\nfile\n")?;
/// let mut corpus = Corpus::new();
/// corpus.extend_from_text("fiel,file\n")?;
/// let checker = WordChecker::new(dictionary, Policy::default())
///     .with_corpus(corpus)
///     .with_tokenizer(Tokenizer::new());
/// let worker = checker.clone();
///
/// let found = worker.check_at("the parser reads a fiel", 100);
///
/// assert_eq!(found.len(), 1);
/// assert_eq!(found[0].word(), "fiel");
/// assert_eq!(found[0].span(), Span::new(119, 123));
/// assert!(worker.accepts("parser"));
/// assert!(worker.explain("parser").is_accepted());
/// assert_eq!(worker.dictionary().languages(), 1);
/// assert_eq!(worker.corpus().len(), 1);
/// assert_eq!(worker.policy().maximum_suggestions(), 5);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct WordChecker {
    state: Arc<CheckerState>,

    /// Shared suggestion cache, keyed by word; cloned handles reuse it.
    suggested: Arc<SuggestionCache>,
}

#[derive(Debug, Clone)]
struct CheckerState {
    dictionary: Dictionary,
    policy: Policy,
    tokenizer: Tokenizer,

    /// Known misspellings, consulted only after dictionary rejection.
    corpus: Corpus,
}

/// Maximum distinct words the suggestion cache remembers before eviction.
const CACHE_LIMIT: usize = 16_384;

/// Most distinct words one worker's verdict memo remembers before it starts over.
const MEMO_LIMIT: usize = 4_096;

type Suggestions = Arc<[CompactString]>;

/// The verdicts one worker has already reached on words out of context, so a repeated word is
/// judged once.
///
/// Scoped to one checker state: a checker forked by [`WordChecker::with_corpus`] or
/// [`WordChecker::with_tokenizer`] has a state of its own, and the memo starts over for it. The
/// state is held weakly so that its allocation, and with it the identity, cannot be reused by
/// another state while the memo remembers it.
#[derive(Debug, Default)]
pub(crate) struct VerdictMemo {
    owner: Weak<CheckerState>,
    verdicts: FxHashMap<CompactString, MemoizedVerdict>,
}

#[derive(Debug)]
enum MemoizedVerdict {
    Accepted,

    /// Rejected out of context, with what to report once some context has rejected it too.
    Rejected(Option<Rejection>),
}

/// What is reported about a word that nothing accepts.
#[derive(Debug)]
enum Rejection {
    Miscapitalized(CompactString),
    Corrected(Suggestions),
    Unknown(Suggestions),
}

#[derive(Debug)]
struct SuggestionCache {
    entries: RwLock<CacheEntries>,
    limit: usize,
}

#[derive(Debug, Default)]
struct CacheEntries {
    words: FxHashMap<CompactString, SuggestionEntry>,

    /// Every key of `words`, in the order the eviction hand reaches them.
    clock: VecDeque<CompactString>,
}

#[derive(Debug)]
enum SuggestionEntry {
    Ready {
        suggestions: Suggestions,

        /// Whether the entry was read since the eviction hand last passed it.
        referenced: AtomicBool,
    },
    InFlight(Arc<SuggestionFlight>),
}

#[derive(Debug)]
struct SuggestionFlight {
    state: Mutex<FlightState>,
    changed: Condvar,
}

#[derive(Debug)]
struct FlightState {
    outcome: FlightOutcome,

    #[cfg(test)]
    waiters: usize,
}

#[derive(Debug)]
enum FlightOutcome {
    Running,
    Ready(Suggestions),
    Retry,
}

enum CacheAction {
    Ready(Suggestions),
    Wait(Arc<SuggestionFlight>),
    Fill(Arc<SuggestionFlight>),
    Uncached,
}

struct PendingFill<'cache, 'word> {
    cache: &'cache SuggestionCache,
    word: &'word str,
    flight: Arc<SuggestionFlight>,
    published: bool,
}

/// The most hyphen-separated parts a run may have and still be judged as one compound.
///
/// Four is where English stops: `state-of-the-art` is a word and `foo-bar-baz-qux` is a slug, a
/// command line, or a kebab-case name. The limit matters because a part is allowed to pass on
/// weaker grounds than a word standing alone — a lone letter passes, and a prefix passes — so
/// without it a long enough chain of fragments would be waved through as though someone had
/// written a word. Past the limit each part is checked on its own.
const MAX_COMPOUND_PARTS: usize = 4;

/// The prefixes English hyphenates onto a word rather than writing as one.
///
/// A dictionary that happens to list one of these as a word makes its entry here redundant and
/// harmless. The ones that matter are those no dictionary lists — `pre`, `multi`, `pseudo`,
/// `quasi` — which a project can otherwise accept only by putting the fragment in its word list,
/// where it is then accepted everywhere, including where it is genuinely a typo.
///
/// Matched without regard to case, so that a heading's `Pre-Commit` reads as the same word its
/// paragraph writes in lower case.
const HYPHENATED_PREFIXES: &[&str] = &[
    "anti", "bi", "co", "counter", "cyber", "de", "extra", "hyper", "hypo", "inter", "intra", "macro", "meta", "micro", "mid", "mono",
    "multi", "neo", "non", "poly", "post", "pre", "pro", "proto", "pseudo", "quasi", "re", "semi", "sub", "super", "supra", "trans", "tri",
    "ultra", "un", "uni",
];

impl WordChecker {
    /// Creates a checker over `dictionary`, admitting whatever `policy` admits.
    ///
    /// See [`WordChecker`] for a complete construction and checking example.
    #[must_use]
    pub fn new(dictionary: Dictionary, policy: Policy) -> Self {
        Self {
            state: Arc::new(CheckerState {
                dictionary,
                policy,
                tokenizer: Tokenizer::new(),
                corpus: Corpus::new(),
            }),
            suggested: Arc::new(SuggestionCache::new(
                // #[gamma::skip(expr.decrement, expr.increment, tag = "performance-only", reason = "Changing the private default cache capacity by one affects memory/eviction timing only. Suggestions are pure and recomputed after eviction; there is no public capacity setting/accessor or documented exact-capacity requirement.")]
                CACHE_LIMIT,
            )),
        }
    }

    /// Consults `corpus` for words the dictionary rejects.
    ///
    /// See [`Corpus`] for loading corrections and [`WordChecker`] for checking with them.
    #[must_use]
    pub fn with_corpus(mut self, corpus: Corpus) -> Self {
        Arc::make_mut(&mut self.state).corpus = corpus;
        self
    }

    /// The corpus of known misspellings being consulted.
    ///
    /// See [`WordChecker`] for a configured-corpus example.
    #[must_use]
    pub fn corpus(&self) -> &Corpus {
        &self.state.corpus
    }

    /// Replaces the tokenizer.
    ///
    /// See [`Tokenizer`] for available behavior and [`WordChecker`] for composition.
    #[must_use]
    pub fn with_tokenizer(mut self, tokenizer: Tokenizer) -> Self {
        Arc::make_mut(&mut self.state).tokenizer = tokenizer;
        self
    }

    /// The policy in force.
    ///
    /// See [`WordChecker`] for an accessor example.
    #[must_use]
    pub fn policy(&self) -> &Policy {
        &self.state.policy
    }

    /// The dictionary being consulted.
    ///
    /// See [`WordChecker`] for an accessor example.
    #[must_use]
    pub fn dictionary(&self) -> &Dictionary {
        &self.state.dictionary
    }

    /// Checks `text`, with spans relative to the start of `text`.
    ///
    /// See [`WordChecker`] for the offset-aware form and complete result inspection.
    #[must_use]
    pub fn check(&self, text: &str) -> Vec<Misspelling> {
        self.check_at(text, 0)
    }

    /// Checks `text`, with spans relative to `base`.
    ///
    /// `base` is the offset of `text` within the file it was extracted from, so the spans coming
    /// back point into the original source rather than into the fragment.
    ///
    /// See [`WordChecker`] for a base-offset example.
    #[must_use]
    pub fn check_at(&self, text: &str, base: usize) -> Vec<Misspelling> {
        let mut found = Vec::new();
        self.check_into(text, base, &mut found, &mut Vec::new(), &mut Vec::new());
        found
    }

    /// Checks `text` into caller-owned buffers.
    ///
    /// The buffers are the point: checking a large tree means checking hundreds of thousands of
    /// small fragments, and an allocation per fragment is the difference between a tool that runs
    /// on every save and one that runs in CI only.
    ///
    /// # Examples
    ///
    /// ```
    /// use cargo_spellotron_engine::{Dictionary, Misspelling, Policy, Word, WordChecker};
    ///
    /// let dictionary = Dictionary::new("SET UTF-8\n", "1\nfile\n")?;
    /// let checker = WordChecker::new(dictionary, Policy::default());
    /// let mut found: Vec<Misspelling> = Vec::new();
    /// let mut words: Vec<Word<'_>> = Vec::new();
    /// let mut suggestions = Vec::new();
    ///
    /// checker.check_into("fiel", 40, &mut found, &mut words, &mut suggestions);
    /// assert_eq!(found[0].span().start, 40);
    ///
    /// found.clear();
    /// checker.check_into("file", 80, &mut found, &mut words, &mut suggestions);
    /// assert!(found.is_empty());
    /// # Ok::<(), cargo_spellotron_engine::WordError>(())
    /// ```
    pub fn check_into<'a>(
        &self,
        text: &'a str,
        base: usize,
        found: &mut Vec<Misspelling>,
        words: &mut Vec<Word<'a>>,
        _suggestions: &mut Vec<String>,
    ) {
        words.clear();
        self.state.tokenizer.tokenize_into(text, base, words);

        for word in words.iter() {
            if self.accepts_out_of_context(word) || self.accepts_in_context(text, base, word) {
                continue;
            }

            found.push(self.rejection(word.text()).misspelling(word));
        }
    }

    /// [`WordChecker::check_into`], reusing the verdicts `memo` reached on earlier occurrences.
    pub(crate) fn check_memoized_into<'a>(
        &self,
        text: &'a str,
        base: usize,
        found: &mut Vec<Misspelling>,
        words: &mut Vec<Word<'a>>,
        memo: &mut VerdictMemo,
    ) {
        words.clear();
        self.state.tokenizer.tokenize_into(text, base, words);
        memo.scope_to(&self.state);

        for word in words.iter() {
            // Context can only accept, and differs between occurrences, so it is asked afresh of
            // every occurrence the memo rejects.
            if memo.accepts(word.text(), || self.accepts_out_of_context(word)) || self.accepts_in_context(text, base, word) {
                continue;
            }

            found.push(memo.misspelling(word, || self.rejection(word.text())));
        }
    }

    /// Whether `word` is accepted without looking at the text around it.
    fn accepts_out_of_context(&self, word: &Word<'_>) -> bool {
        // Acceptance includes the allow list, so carrying shape admission straight into it
        // avoids looking up and case-folding the same ordinary token twice.
        !self.policy().admits_shape(word) || self.accepts(word.text())
    }

    /// What to report about `word`, which nothing accepts.
    fn rejection(&self, word: &str) -> Rejection {
        if let Some(expected) = self.expected_casing(word) {
            return Rejection::Miscapitalized(expected);
        }

        // The corpus before the suggestion search, because a hit makes the search moot: it
        // already holds the answer the search would be guessing at, and the search is the most
        // expensive thing a run does.
        if let Some(corrections) = self.corpus().shared_corrections(word) {
            return Rejection::Corrected(corrections);
        }

        Rejection::Unknown(self.shared_suggestions(word))
    }

    /// Whether `word` came out of a longer run that is acceptable as it was written.
    ///
    /// The tokenizer breaks `mother-in-law` into three words and `MacOS` into two, and both are
    /// right: a compound nobody lists is still checkable component by component, and `well-knwon`
    /// should be reported on the half that is wrong. But a run that *is* listed whole is then
    /// never looked up in the form it was written, and the only way to accept it would be to list
    /// each component separately — which also accepts them everywhere else, and which for `MacOS`
    /// means accepting the word `Mac` throughout the project.
    ///
    /// That last case is the one that matters most, because a word list entry carrying capitals
    /// exists precisely to pin a spelling such as `MacOS`, `GitHub`, or `LaTeX`, and an entry that
    /// silently never matches is worse than no feature at all.
    ///
    /// A run the lists do not hold whole may still be a hyphenated compound, in which case the
    /// part `word` came out of is what decides it, as [`WordChecker::accepts_compound_part`] explains.
    ///
    /// The run is recovered from the source text rather than carried on the word, because the
    /// tokenizer's job is to say what the words are and this is a question about what lay between
    /// and around them. It is asked only of words that have already failed, so the common path
    /// never pays for it.
    fn accepts_in_context(&self, text: &str, base: usize, word: &Word<'_>) -> bool {
        let Some((run, at)) = surrounding_run(text, base, word.span()) else {
            return false;
        };

        self.accepts(run) || self.accepts_compound_part(run, at)
    }

    /// Whether the word at byte `at` of `run` sits in a part of a compound that is itself a word.
    ///
    /// A hyphenated compound is judged part by part rather than letter by letter, because its
    /// parts are what a reader wrote and what a fix would have to rewrite. Each part is a word
    /// when the dictionary or the word list knows it, when the policy would not have looked it up
    /// standing alone, or — in any position but the last — when it is one of the prefixes English
    /// hyphenates onto a word rather than writing as one.
    ///
    /// That last source is what makes the rule worth having. A dictionary in Hunspell's format
    /// already breaks a compound at its hyphens, so `non-trivial`, `re-run` and `well-known` are
    /// accepted whole before this is ever asked; what is left over is `pre-commit` and its
    /// relatives, whose leading part is a prefix no dictionary lists on its own. Accepting it here
    /// rather than in the project's word list is the difference between accepting `pre` in front
    /// of a word and accepting it everywhere, including where it is a typo for `per`.
    ///
    /// Judging the part rather than the whole compound is what keeps the finding useful when a
    /// compound is wrong: `pre-comit` reports `comit` alone, which is the word a fix rewrites and
    /// the text an editor underlines, and says nothing about the prefix, which is not what is
    /// wrong with it.
    ///
    /// Asked only of a word that has already failed every cheaper test, so an ordinary run pays
    /// nothing for it.
    fn accepts_compound_part(&self, run: &str, at: usize) -> bool {
        let parts = run.split('-').count();

        // An empty part means a hyphen with nothing on one side of it, which is punctuation
        // rather than a compound: `pre- commit` is a dash and two words.
        if !(2..=MAX_COMPOUND_PARTS).contains(&parts) || run.split('-').any(str::is_empty) {
            return false;
        }

        run.split('-')
            .enumerate()
            .scan(0usize, |start, (index, part)| {
                let from = *start;
                *start = from.saturating_add(part.len()).saturating_add(1);

                Some((index, from, part))
            })
            .find(|&(_, from, part)|
            // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "at is a token start inside some nonempty part. Earlier parts end before at; the first part whose end is after at is necessarily its containing part. Removing the redundant lower bound cannot select a later part.")]
            at >= from &&
            // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "Token starts cannot be the byte at a part end: that byte is a hyphen, which starts no Word. Therefore the added equality case is unreachable for the tokenizer-produced at argument.")]
            at < from.saturating_add(part.len()))
            .is_some_and(|(index, _, part)| self.accepts_part(part, index.saturating_add(1) < parts))
    }

    /// Whether one part of a hyphenated compound is a word, `leading` if another part follows it.
    fn accepts_part(&self, part: &str, leading: bool) -> bool {
        // A part the policy declines to look up standing alone cannot be what is wrong with the
        // compound. This is deliberately what decides `e-mail` and `x-ray`: a single letter has no
        // spelling to get wrong, the checker already refuses to judge one, and refusing the
        // compound over it would report `mail` and `ray`, which are spelled correctly.
        if !self.policy().admits(&Word::new(
            part,
            Span::new(
                // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "These construct temporary Word spans only for Policy admission or explain. Those paths inspect Word.text (character count/caps/digits/allow-list), never Word.span. Changing either temporary span bound has no observable effect.")]
                0,
                // #[gamma::skip(expr.decrement, expr.increment, tag = "equivalent", reason = "These construct temporary Word spans only for Policy admission or explain. Those paths inspect Word.text (character count/caps/digits/allow-list), never Word.span. Changing either temporary span bound has no observable effect.")]
                part.len(),
            ),
        )) {
            return true;
        }

        self.accepts(part) || (leading && HYPHENATED_PREFIXES.iter().any(|prefix| part.eq_ignore_ascii_case(prefix)))
    }

    /// The capitalization `word` should have had, if it is known under exactly one other casing.
    ///
    /// Two sources, answering slightly different questions. The word list is asked first and can
    /// answer in either direction, because an entry such as `GitHub` or `iPhone` records a
    /// spelling a project has deliberately chosen. The dictionary is then asked whether the word
    /// is one it knows only capitalized — `paris`, `english`, `tuesday` — which it can only be
    /// asked by trying the forms, since a dictionary answers questions rather than listing itself.
    ///
    /// The lowercase form is deliberately not tried against the dictionary: Hunspell already
    /// accepts the capitalized and upper-cased forms of a lowercase entry, so a word that reaches
    /// here and has a known lower-case form is a case the dictionary has explicitly refused.
    #[must_use]
    fn expected_casing(&self, word: &str) -> Option<CompactString> {
        if let Some(entry) = self.policy().allowed_words().expected_casing(word) {
            return Some(CompactString::new(entry));
        }

        [capitalized(word), CompactString::new(word.to_uppercase())]
            .into_iter()
            .find(|candidate|
            // #[gamma::skip(logical.and_remove_left, tag = "equivalent", reason = "expected_casing is reached only after accepts(word) rejected dictionary membership. If a candidate equals word, dictionary.check(candidate) must therefore be false, so its inequality guard is redundant.")]
            candidate != word && self.dictionary().check(candidate))
    }

    /// Checks a document with borrowed options.
    ///
    /// This form is useful to applications that already cache configured
    /// [`WordChecker`] instances. Most callers should use [`Checker`](crate::Checker).
    ///
    /// See [`WordChecker`] for a complete example.
    #[must_use]
    pub fn check_document(&self, document: Document<'_>, options: CheckOptions<'_>) -> Vec<Diagnostic> {
        check_document_impl(self, document, options)
    }

    /// Checks a document into caller-owned output while reusing caller-owned scratch.
    ///
    /// `observe` sees every shape-admitted token in a selected segment, including words accepted by
    /// an allow list. Inline suppressions are applied before the callback, so applications can
    /// derive higher-domain findings from this token stream without extracting, tokenizing, or
    /// interpreting directives a second time. Observed values are never added to the spelling
    /// diagnostics.
    ///
    /// This extracts the segments from the document's language and then defers to
    /// [`WordChecker::check_document_segments_into`]; a caller that has already selected the spans
    /// to check can call that function directly.
    ///
    /// See [`WordChecker`] for a complete example.
    pub fn check_document_into(
        &self,
        document: Document<'_>,
        options: CheckOptions<'_>,
        scratch: &mut CheckScratch,
        diagnostics: &mut Vec<Diagnostic>,
        observe: impl FnMut(SegmentKind, &Word<'_>),
    ) {
        check_document_into_impl(self, document, options, scratch, diagnostics, observe);
    }

    /// Checks pre-extracted segments of `source` into caller-owned output, reusing caller-owned
    /// scratch.
    ///
    /// This is the same pipeline as [`WordChecker::check_document_into`] with the extraction step
    /// lifted out: the caller supplies the segments — their spans must be verbatim byte ranges into
    /// `source`, exactly as an extractor would produce — and everything downstream (tokenizing,
    /// policy, dictionary, corrections, suppressions, `[sic]`, arbitration) is identical.
    ///
    /// See [`WordChecker`] for a complete example.
    pub fn check_document_segments_into(
        &self,
        source: &str,
        segments: &[Segment],
        options: CheckOptions<'_>,
        scratch: &mut CheckScratch,
        diagnostics: &mut Vec<Diagnostic>,
        observe: impl FnMut(SegmentKind, &Word<'_>),
    ) {
        check_document_segments_into_impl(self, source, segments, options, scratch, diagnostics, observe);
    }

    /// Why `word` would be accepted or reported, without checking anything around it.
    ///
    /// This walks the same rules as [`WordChecker::check_into`], in the same order, and stops at the
    /// one that decides. Two rules it cannot apply are the ones that need the surrounding text:
    /// a word is not tested for membership of a compound here, and directives in the source are
    /// not read. Both only ever accept, so a verdict of [`Verdict::Unknown`] means the word is
    /// reportable *somewhere*, not that it is reported everywhere.
    ///
    /// See [`WordChecker`] for an explanation example and [`Verdict`] for inspection.
    #[must_use]
    pub fn explain(&self, word: &str) -> Verdict {
        let token = Word::new(
            word,
            Span::new(
                // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "These construct temporary Word spans only for Policy admission or explain. Those paths inspect Word.text (character count/caps/digits/allow-list), never Word.span. Changing either temporary span bound has no observable effect.")]
                0,
                // #[gamma::skip(expr.decrement, expr.increment, tag = "equivalent", reason = "These construct temporary Word spans only for Policy admission or explain. Those paths inspect Word.text (character count/caps/digits/allow-list), never Word.span. Changing either temporary span bound has no observable effect.")]
                word.len(),
            ),
        );

        let shape = token.shape();

        if shape.char_len < self.policy().minimum_word_length() {
            return Verdict::TooShort {
                min_length: self.policy().minimum_word_length(),
            };
        }

        if self.policy().skips_acronyms() && shape.is_all_caps {
            return Verdict::AllCaps;
        }

        if self.policy().skips_words_with_digits() && shape.has_digit {
            return Verdict::HasDigit;
        }

        if self.policy().allowed_words().contains(word) {
            return Verdict::Allowed;
        }

        if self.accepts(word) {
            return Verdict::Known;
        }

        if let Some(expected) = self.expected_casing(word) {
            return Verdict::Miscapitalized {
                expected: expected.to_string(),
            };
        }

        if let Some(corrections) = self.corpus().corrections(word) {
            return Verdict::KnownMisspelling { corrections };
        }

        let mut suggestions = Vec::new();
        self.suggest_into(word, &mut suggestions);

        Verdict::Unknown { suggestions }
    }

    /// What `word` might have been, best first, appended to `out`.
    ///
    /// Answers from the cache shared by cloned handles, because repeated unknown words cannot have
    /// different suggestions.
    ///
    /// See [`Dictionary::suggest`] for the append-and-limit behavior used here.
    pub fn suggest_into(&self, word: &str, out: &mut Vec<String>) {
        out.extend(
            self.shared_suggestions(word)
                .iter()
                .map(|suggestion| String::from(suggestion.as_str())),
        );
    }

    /// What `word` might have been, best first, as the cache holds it.
    fn shared_suggestions(&self, word: &str) -> Suggestions {
        if
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "With maximum_suggestions zero, taking the cache path only fills an empty suggestion entry, since Dictionary::suggest(word, 0) produces nothing. Public suggestions and diagnostics are unchanged; cache work is unnecessary.")]
        self.policy().maximum_suggestions() == 0 {
            return Arc::new([]);
        }

        self.suggested.get_or_fill(word, &|| {
            let mut fresh = Vec::new();
            self.dictionary().suggest(word, self.policy().maximum_suggestions(), &mut fresh);

            fresh.into_iter().map(CompactString::from).collect()
        })
    }

    /// Whether the dictionary recognizes `word`.
    ///
    /// The possessive is handled here rather than in the tokenizer, because whether `parser's`
    /// needs splitting depends on the dictionary: some list the possessive form and some do not,
    /// and stripping it unconditionally would move the span of every such diagnostic off the
    /// word the reader is looking at.
    ///
    /// See [`WordChecker`] for a direct acceptance example.
    #[must_use]
    pub fn accepts(&self, word: &str) -> bool {
        // The allow list is consulted here as well as in the policy, which skips such words before
        // they are ever looked up. The duplication is deliberate: this predicate is what callers
        // ask when they want to know whether a word is acceptable, and an answer that depended on
        // which of two paths the caller happened to take would be a trap.
        if self.policy().allowed_words().contains(word) || self.dictionary().check(word) {
            return true;
        }

        possessive_stem(word).is_some_and(|stem| self.policy().allowed_words().contains(stem) || self.dictionary().check(stem))
    }
}

impl VerdictMemo {
    fn scope_to(&mut self, state: &Arc<CheckerState>) {
        if !core::ptr::eq(self.owner.as_ptr(), Arc::as_ptr(state)) {
            self.owner = Arc::downgrade(state);
            self.verdicts.clear();
        }
    }

    /// Whether `word` is accepted out of context, asking `judge` only the first time.
    fn accepts(&mut self, word: &str, judge: impl FnOnce() -> bool) -> bool {
        if let Some(verdict) = self.verdicts.get(word) {
            return matches!(verdict, MemoizedVerdict::Accepted);
        }

        let accepted = judge();

        if self.verdicts.len() >= MEMO_LIMIT {
            self.verdicts.clear();
        }

        let verdict = if accepted {
            MemoizedVerdict::Accepted
        } else {
            MemoizedVerdict::Rejected(None)
        };
        let _ = self.verdicts.insert(CompactString::new(word), verdict);

        accepted
    }

    /// The finding for `word`, which [`VerdictMemo::accepts`] rejected, asking `judge` what to
    /// report only the first time.
    fn misspelling(&mut self, word: &Word<'_>, judge: impl FnOnce() -> Rejection) -> Misspelling {
        match self.verdicts.get_mut(word.text()) {
            Some(MemoizedVerdict::Rejected(rejection)) => rejection.get_or_insert_with(judge).misspelling(word),
            _ => judge().misspelling(word),
        }
    }
}

impl Rejection {
    fn misspelling(&self, word: &Word<'_>) -> Misspelling {
        match self {
            Self::Miscapitalized(expected) => Misspelling::miscapitalized(word.text(), word.span(), expected),
            Self::Corrected(corrections) => Misspelling::corrected_by(word.text(), word.span(), Arc::clone(corrections)),
            Self::Unknown(suggestions) => Misspelling::suggested(word.text(), word.span(), Arc::clone(suggestions)),
        }
    }
}

impl SuggestionCache {
    fn new(limit: usize) -> Self {
        Self {
            entries: RwLock::new(CacheEntries::default()),
            limit,
        }
    }

    fn get_or_fill(&self, word: &str, fill: &dyn Fn() -> Suggestions) -> Suggestions {
        self.get_or_try_fill(word, &|| Some(fill()))
            .expect("only a fill that gives up yields None, and this one always returns suggestions")
    }

    /// The suggestions for `word`, from the cache or from `fill`, or `None` if this caller was
    /// the one to fill them and `fill` gave up, which wakes every waiter to try again.
    fn get_or_try_fill(&self, word: &str, fill: &dyn Fn() -> Option<Suggestions>) -> Option<Suggestions> {
        loop {
            match self.action(word) {
                CacheAction::Ready(suggestions) => return Some(suggestions),
                CacheAction::Wait(flight) => {
                    if let Some(suggestions) = flight.wait() {
                        return Some(suggestions);
                    }
                }
                CacheAction::Fill(flight) => {
                    let mut pending = PendingFill::new(self, word, Arc::clone(&flight));
                    let suggestions = fill()?;

                    // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Without publishing, the word's entry stays in flight and its waiters are never woken, so every later lookup of the word blocks forever.")]
                    self.publish(word, &flight, Arc::clone(&suggestions));
                    // #[gamma::skip(stmt.delete_assign, tag = "performance-only", reason = "After publish, the cache entry is Ready, not InFlight. An extra PendingFill abandonment cannot remove it because abandon requires matching InFlight identity. It only marks the already-completed flight Retry and notifies waiters, which loop through action and receive the same Ready value (or recompute if normal eviction intervenes).")]
                    pending.published =
                    // #[gamma::skip(literal.bool_flip, tag = "performance-only", reason = "After publish, the cache entry is Ready, not InFlight. An extra PendingFill abandonment cannot remove it because abandon requires matching InFlight identity. It only marks the already-completed flight Retry and notifies waiters, which loop through action and receive the same Ready value (or recompute if normal eviction intervenes).")]
                    true;

                    return Some(suggestions);
                }
                CacheAction::Uncached => return fill(),
            }
        }
    }

    fn action(&self, word: &str) -> CacheAction {
        // Read-scalable fast path: most calls hit an already-cached word.
        {
            let entries = read_recover(&self.entries);
            if let Some(entry) = entries.words.get(word) {
                return entry.action();
            }
        }

        let mut entries = write_recover(&self.entries);

        // Double-check: another thread may have inserted while we waited for the write lock.
        if let Some(entry) = entries.words.get(word) {
            return entry.action();
        }

        if entries.words.len() >= self.limit && !entries.evict_one() {
            return CacheAction::Uncached;
        }

        let flight = Arc::new(SuggestionFlight::new());
        let key = CompactString::new(word);
        entries.clock.push_back(key.clone());
        let _ = entries.words.insert(key, SuggestionEntry::InFlight(Arc::clone(&flight)));
        drop(entries);

        CacheAction::Fill(flight)
    }

    // #[gamma::skip(fn_value.unit, tag = "timeout", reason = "Without publishing, the word's entry stays in flight and its waiters are never woken, so every later lookup of the word blocks forever.")]
    fn publish(&self, word: &str, flight: &Arc<SuggestionFlight>, suggestions: Suggestions) {
        let mut entries = write_recover(&self.entries);

        if let Some(entry) = entries.words.get_mut(word)
            && matches!(entry, SuggestionEntry::InFlight(current) if Arc::ptr_eq(current, flight))
        {
            *entry = SuggestionEntry::Ready {
                suggestions: Arc::clone(&suggestions),
                referenced: AtomicBool::new(false),
            };
        }

        drop(entries);
        flight.complete(suggestions);
    }

    // #[gamma::skip(fn_value.unit, cond.always_false, tag = "timeout", reason = "Leaving an abandoned fill's entry in flight makes every later lookup of the word wait on a flight that never completes, or spin through retries of it, so the suite hangs.")]
    fn abandon(&self, word: &str, flight: &Arc<SuggestionFlight>) {
        let mut entries = write_recover(&self.entries);
        let remove = matches!(entries.words.get(word), Some(SuggestionEntry::InFlight(current)) if Arc::ptr_eq(current, flight));

        if remove {
            let _ = entries.words.remove(word);
            entries.clock.retain(|queued| queued != word);
        }

        drop(entries);
        flight.retry();
    }

    /// Blocks the calling thread until `expected` callers are parked waiting on `word`'s
    /// in-flight suggestion, used only to make concurrent tests deterministic.
    #[cfg(test)]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn wait_for_waiters(&self, word: &str, expected: usize) {
        let flight = {
            let entries = read_recover(&self.entries);
            let Some(SuggestionEntry::InFlight(flight)) = entries.words.get(word) else {
                panic!("`{word}` has no in-flight suggestion");
            };

            let flight = Arc::clone(flight);
            drop(entries);
            flight
        };

        let mut state = lock_recover(&flight.state);

        while state.waiters < expected {
            state = wait_recover(&flight.changed, state);
        }

        drop(state);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        let entries = read_recover(&self.entries);
        assert_eq!(
            entries.clock.len(),
            entries.words.len(),
            "the eviction hand reaches every cached word once"
        );
        entries.words.len()
    }
}

impl CacheEntries {
    /// Removes one ready word the eviction hand finds unread since it last passed, or returns
    /// `false` if every word is still being computed.
    ///
    /// A read word loses its mark and goes to the back of the queue, so two turns of the hand are
    /// enough to reach a ready word. Each mark cleared was set by a read, so the work is constant
    /// per cache access on average.
    fn evict_one(&mut self) -> bool {
        for _ in 0..self.clock.len().saturating_mul(
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Two passes reach every ready word: the first clears each read mark and the second evicts the first unmarked one, so a third pass only runs when every entry is in flight. Each such pass pops and pushes back every word, a full rotation that leaves the clock order and the false result unchanged.")]
            2,
        ) {
            let Some(word) = self.clock.pop_front() else {
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Unreachable: clock and words hold the same keys, and each iteration either returns or pushes the popped word back, so the clock keeps its starting length throughout the bounded loop and pop_front never yields None.")]
                return false;
            };

            match self.words.get(&word) {
                Some(SuggestionEntry::Ready { referenced, .. }) if !referenced.swap(false, Ordering::Relaxed) => {
                    let _ = self.words.remove(&word);
                    return true;
                }
                Some(_) => self.clock.push_back(word),
                None => {}
            }
        }

        false
    }
}

impl SuggestionEntry {
    fn action(&self) -> CacheAction {
        match self {
            Self::Ready { suggestions, referenced } => {
                if
                // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "Storing the mark when it is already set changes nothing; the load only spares concurrent readers a write to a shared cache line.")]
                !referenced.load(Ordering::Relaxed) {
                    referenced.store(true, Ordering::Relaxed);
                }

                CacheAction::Ready(Arc::clone(suggestions))
            }
            Self::InFlight(flight) => CacheAction::Wait(Arc::clone(flight)),
        }
    }
}

impl SuggestionFlight {
    #[cfg_attr(
        not(all(loom, feature = "loom")),
        expect(clippy::missing_const_for_fn, reason = "loom's primitives have no const constructors")
    )]
    fn new() -> Self {
        Self {
            state: Mutex::new(FlightState {
                outcome: FlightOutcome::Running,

                #[cfg(test)]
                waiters: 0,
            }),
            changed: Condvar::new(),
        }
    }

    // #[gamma::skip(fn_value.none, tag = "timeout", reason = "Waiters that never park spin through the cache contending for the lock the filling thread needs, so the concurrent tests exceed their budget.")]
    fn wait(&self) -> Option<Suggestions> {
        let mut state = lock_recover(&self.state);

        loop {
            match &state.outcome {
                FlightOutcome::Ready(suggestions) => {
                    return
                // #[gamma::skip(option.some_to_none, return_value.default, tag = "performance-only", reason = "Returning None instead of Ready suggestions from private SuggestionFlight::wait requests a retry. get_or_fill loops through action, which returns the same cached Ready suggestions. If ordinary eviction intervened it computes the same pure dictionary result again. This changes extra locking/work, not public results; a private wait-return assertion would manufacture a non-user-visible distinction.")]
                Some(Arc::clone(suggestions));
                }
                FlightOutcome::Retry => return None,
                FlightOutcome::Running => {
                    #[cfg(test)]
                    {
                        state.waiters = state.waiters.saturating_add(1);
                        self.changed.notify_all();
                    }

                    // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "The waiter spins holding the lock, so the flight can never finish and the ordinary suite hangs. The Loom models run by tests/loom.rs detect the stall.")]
                    state = wait_recover(&self.changed, state);

                    #[cfg(test)]
                    {
                        state.waiters = state.waiters.saturating_sub(1);
                    }
                }
            }
        }
    }

    // #[gamma::skip(fn_value.unit, stmt.delete_assign, tag = "timeout", reason = "A flight whose outcome is never set to ready leaves its waiters parked forever, so the suite hangs.")]
    fn complete(&self, suggestions: Suggestions) {
        let mut state = lock_recover(&self.state);
        state.outcome = FlightOutcome::Ready(suggestions);
        drop(state);
        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Parked waiters are never woken, so the ordinary suite hangs. The Loom models run by tests/loom.rs detect the lost wake-up.")]
        self.changed.notify_all();
    }

    // #[gamma::skip(fn_value.unit, stmt.delete_assign, tag = "timeout", reason = "A flight whose outcome is never set to retry leaves its waiters parked forever, so the suite hangs.")]
    fn retry(&self) {
        let mut state = lock_recover(&self.state);
        state.outcome = FlightOutcome::Retry;
        drop(state);
        // #[gamma::skip(stmt.delete_call, tag = "timeout", reason = "Parked waiters are never woken, so the ordinary suite hangs. The Loom models run by tests/loom.rs detect the lost wake-up.")]
        self.changed.notify_all();
    }
}

impl<'cache, 'word> PendingFill<'cache, 'word> {
    const fn new(cache: &'cache SuggestionCache, word: &'word str, flight: Arc<SuggestionFlight>) -> Self {
        Self {
            cache,
            word,
            flight,
            published: false,
        }
    }
}

impl Drop for PendingFill<'_, '_> {
    // #[gamma::skip(fn_value.unit, cond.always_false, stmt.delete_call, tag = "timeout", reason = "A fill that gives up without abandoning its entry leaves the word in flight forever, so every later lookup of it blocks.")]
    fn drop(&mut self) {
        if !self.published {
            self.cache.abandon(self.word, &self.flight);
        }
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_recover<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write_recover<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

fn wait_recover<'a, T>(condition: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condition.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

/// `word` with its first character upper-cased and the rest left alone.
///
/// The rest is left alone rather than lower-cased so that `iPhone` asked about as `IPhone` is not
/// silently flattened, and so that the only difference between the candidate and the word is the
/// one being tested.
fn capitalized(word: &str) -> CompactString {
    let mut characters = word.chars();

    characters.next().map_or_else(CompactString::default, |first| {
        let mut out = CompactString::default();
        out.extend(first.to_uppercase());
        out.push_str(characters.as_str());
        out
    })
}

/// The run `span` was carved out of, or `None` if there is nothing more to it than the word.
///
/// `span` is measured from `base`, the offset of `text` in the file it came from. A run reaches
/// over the characters that hold an identifier or a compound together — letters, digits, `_`, and
/// `-` — and stops at everything else, so `well-known` and `MacOS` grow while the dash in
/// `see -- below` and the space in `mother in law` do not. The result is `None` when the run
/// turned out to be the word itself, which saves the caller a lookup it has already made.
///
/// The offset returned beside the run is where the word starts within it, which is what lets a
/// compound be judged on the part the word came out of rather than on all of them.
fn surrounding_run(text: &str, base: usize, span: Span) -> Option<(&str, usize)> {
    let word = span.start.checked_sub(base)?;
    let end = span.end.checked_sub(base)?;

    let head = text.get(..word)?;
    let start = head.trim_end_matches(joins_a_run).len();

    let tail = text.get(end..)?;
    let end = text.len().saturating_sub(tail.trim_start_matches(joins_a_run).len());

    let run = text.get(start..end)?;

    (run.len() > span.len()).then_some((run, word.saturating_sub(start)))
}

/// Whether `character` keeps the text on either side of it in one run.
fn joins_a_run(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '-'
}

/// The stem of a possessive, if `word` is one.
fn possessive_stem(word: &str) -> Option<&str> {
    let stem = word
        .strip_suffix("'s")
        .or_else(|| word.strip_suffix("\u{2019}s"))
        .or_else(|| word.strip_suffix("'S"))
        .or_else(|| word.strip_suffix("\u{2019}S"))?;

    (!stem.is_empty()).then_some(stem)
}

/// Runs the suggestion cache's concurrency models, for the dedicated Loom test target.
#[cfg(all(loom, feature = "loom"))]
#[doc(hidden)]
pub fn run_loom_models() {
    loom_models::concurrent_callers_share_one_fill();
    loom_models::a_fill_that_gives_up_wakes_every_waiter_to_retry();
    loom_models::a_full_cache_never_evicts_a_word_in_flight();
}

#[cfg(all(loom, feature = "loom"))]
mod loom_models {
    use compact_str::CompactString;
    use loom::model::Builder;
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicUsize, Ordering};
    use loom::thread;

    use super::{SuggestionCache, Suggestions};

    fn model(check: impl Fn() + Send + Sync + 'static) {
        let mut builder = Builder::new();
        builder.preemption_bound = builder.preemption_bound.or(Some(3));
        builder.check(check);
    }

    fn value(word: &str) -> Suggestions {
        Suggestions::from([CompactString::new(word)])
    }

    pub(super) fn concurrent_callers_share_one_fill() {
        model(|| {
            let cache = Arc::new(SuggestionCache::new(4));
            let fills = Arc::new(AtomicUsize::new(0));
            let caller = || {
                let cache = Arc::clone(&cache);
                let fills = Arc::clone(&fills);

                move || {
                    cache.get_or_fill("fiel", &|| {
                        let _ = fills.fetch_add(1, Ordering::Relaxed);
                        value("file")
                    })
                }
            };

            let other = thread::spawn(caller());
            let mine = caller()();

            assert_eq!(mine, value("file"));
            assert_eq!(other.join().expect("the other caller returns"), value("file"));
            assert_eq!(fills.load(Ordering::Relaxed), 1, "one fill serves every caller");
        });
    }

    pub(super) fn a_fill_that_gives_up_wakes_every_waiter_to_retry() {
        model(|| {
            let cache = Arc::new(SuggestionCache::new(4));
            let waiters: Vec<_> = (0..2)
                .map(|_| {
                    let cache = Arc::clone(&cache);
                    thread::spawn(move || cache.get_or_fill("fiel", &|| value("file")))
                })
                .collect();

            let given_up = cache.get_or_try_fill("fiel", &|| None);

            assert!(given_up.is_none_or(|suggestions| suggestions == value("file")));
            for waiter in waiters {
                assert_eq!(waiter.join().expect("a waiter returns"), value("file"));
            }
            assert_eq!(cache.get_or_fill("fiel", &|| value("refilled")), value("file"));
        });
    }

    pub(super) fn a_full_cache_never_evicts_a_word_in_flight() {
        model(|| {
            let cache = Arc::new(SuggestionCache::new(1));
            let other = {
                let cache = Arc::clone(&cache);
                thread::spawn(move || cache.get_or_fill("nmae", &|| value("name")))
            };

            assert_eq!(cache.get_or_fill("fiel", &|| value("file")), value("file"));
            assert_eq!(other.join().expect("the other caller returns"), value("name"));
        });
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;
    use core::panic::AssertUnwindSafe;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::panic::{catch_unwind, resume_unwind};
    use std::sync::{Arc, mpsc};
    use std::thread;

    use compact_str::CompactString;

    use super::{
        CacheAction, FlightOutcome, MEMO_LIMIT, PendingFill, Rejection, SuggestionCache, SuggestionEntry, SuggestionFlight, Suggestions,
        VerdictMemo, WordChecker, lock_recover, read_recover, surrounding_run, write_recover,
    };
    use crate::{Corpus, Dictionary, Misspelling, Policy, Span, Tokenizer, Word};

    fn checker() -> WordChecker {
        let dictionary = Dictionary::new("SET UTF-8\n", "2\nfile\nname\n").expect("fixture dictionary");
        WordChecker::new(dictionary, Policy::default())
    }

    #[test]
    fn cloned_checkers_share_engine_state_and_suggestion_cache() {
        let checker = checker();
        let cloned = checker.clone();

        assert!(Arc::ptr_eq(&checker.state, &cloned.state));
        assert!(Arc::ptr_eq(&checker.suggested, &cloned.suggested));

        checker.suggest_into("fiel", &mut Vec::new());

        assert_eq!(cloned.suggested.len(), 1);
    }

    #[test]
    fn configuring_a_clone_is_copy_on_write_and_keeps_the_valid_cache() {
        let checker = checker();
        let mut corpus = Corpus::new();
        corpus.extend_from_text("fiel,file\n").expect("fixture corpus");

        let with_corpus = checker.clone().with_corpus(corpus);
        let with_tokenizer = checker.clone().with_tokenizer(Tokenizer::new().with_split_identifiers(false));

        assert!(checker.corpus().is_empty());
        assert_eq!(with_corpus.corpus().len(), 1);
        assert_eq!(checker.state.tokenizer, Tokenizer::new());
        assert_eq!(with_tokenizer.state.tokenizer, Tokenizer::new().with_split_identifiers(false));
        assert!(!Arc::ptr_eq(&checker.state, &with_corpus.state));
        assert!(!Arc::ptr_eq(&checker.state, &with_tokenizer.state));
        assert!(Arc::ptr_eq(&checker.suggested, &with_corpus.suggested));
        assert!(Arc::ptr_eq(&checker.suggested, &with_tokenizer.suggested));
    }

    #[test]
    fn concurrent_misses_for_one_word_run_one_fill() {
        let cache = Arc::new(SuggestionCache::new(8));
        let fills = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);

        let generator_cache = Arc::clone(&cache);
        let generator_fills = Arc::clone(&fills);
        let generator = thread::spawn(move || {
            generator_cache.get_or_fill("fiel", &|| {
                let _ = generator_fills.fetch_add(1, Ordering::SeqCst);
                started_tx.send(()).expect("the test is waiting for the fill");
                release_rx.recv().expect("the test releases the fill");
                suggestions("file")
            })
        });

        started_rx.recv().expect("the fill starts");

        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let fills = Arc::clone(&fills);

                thread::spawn(move || {
                    let called = Cell::new(false);
                    let fallback = || {
                        called.set(true);
                        let _ = fills.fetch_add(1, Ordering::SeqCst);
                        suggestions("duplicate")
                    };
                    let _probe = fallback();
                    called.set(false);
                    let _ = fills.fetch_sub(1, Ordering::SeqCst);
                    let result = cache.get_or_fill("fiel", &fallback);
                    (result, called.get())
                })
            })
            .collect();

        cache.wait_for_waiters("fiel", waiters.len());
        release_tx.send(()).expect("the generator is waiting");

        assert_eq!(
            generator.join().expect("the generator returns").as_ref(),
            suggestions("file").as_ref()
        );

        for waiter in waiters {
            let (result, called) = waiter.join().expect("the waiter returns");
            assert_eq!(result.as_ref(), suggestions("file").as_ref());
            assert!(!called, "a waiting caller must not generate another value");
        }

        assert_eq!(fills.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn distinct_words_fill_while_another_word_is_blocked() {
        let cache = Arc::new(SuggestionCache::new(8));
        let (first_started_tx, first_started_rx) = mpsc::sync_channel(0);
        let (first_release_tx, first_release_rx) = mpsc::sync_channel(0);

        let first_cache = Arc::clone(&cache);
        let first = thread::spawn(move || {
            first_cache.get_or_fill("fiel", &|| {
                first_started_tx.send(()).expect("the test is waiting");
                first_release_rx.recv().expect("the test releases the fill");
                suggestions("file")
            })
        });

        first_started_rx.recv().expect("the first fill starts");

        let (second_started_tx, second_started_rx) = mpsc::sync_channel(0);
        let second_cache = Arc::clone(&cache);
        let second = thread::spawn(move || {
            second_cache.get_or_fill("nmae", &|| {
                second_started_tx.send(()).expect("the test is waiting");
                suggestions("name")
            })
        });

        second_started_rx
            .recv()
            .expect("the second key fills while the first is still in flight");
        first_release_tx.send(()).expect("the first fill is waiting");

        assert_eq!(first.join().expect("the first fill returns").as_ref(), suggestions("file").as_ref());
        assert_eq!(
            second.join().expect("the second fill returns").as_ref(),
            suggestions("name").as_ref()
        );
    }

    #[test]
    fn a_panicking_fill_wakes_waiters_and_allows_retry() {
        let cache = Arc::new(SuggestionCache::new(8));
        let fills = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);

        let panicking_cache = Arc::clone(&cache);
        let panicking_fills = Arc::clone(&fills);
        let panicking = thread::spawn(move || {
            panicking_cache.get_or_fill("fiel", &|| {
                let _ = panicking_fills.fetch_add(1, Ordering::SeqCst);
                started_tx.send(()).expect("the test is waiting");
                release_rx.recv().expect("the test releases the fill");
                resume_unwind(Box::new(String::from("deliberate fill panic")));
            })
        });

        started_rx.recv().expect("the panicking fill starts");

        let retrying_cache = Arc::clone(&cache);
        let retrying_fills = Arc::clone(&fills);
        let retrying = thread::spawn(move || {
            retrying_cache.get_or_fill("fiel", &|| {
                let _ = retrying_fills.fetch_add(1, Ordering::SeqCst);
                suggestions("file")
            })
        });

        cache.wait_for_waiters("fiel", 1);
        release_tx.send(()).expect("the panicking fill is waiting");

        let _panic = panicking.join().expect_err("the first fill deliberately panics");
        assert_eq!(retrying.join().expect("a waiter retries").as_ref(), suggestions("file").as_ref());

        let called = Cell::new(false);
        let fallback = || {
            called.set(true);
            let _ = fills.fetch_add(1, Ordering::SeqCst);
            suggestions("duplicate")
        };
        let _probe = fallback();
        called.set(false);
        let _ = fills.fetch_sub(1, Ordering::SeqCst);
        let cached = cache.get_or_fill("fiel", &fallback);

        assert_eq!(cached.as_ref(), suggestions("file").as_ref());
        assert!(!called.get(), "the cached value must bypass the fallback");
        assert_eq!(fills.load(Ordering::SeqCst), 2);
    }

    #[test]
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the guard must stay held while unwinding to exercise mutex poison recovery"
    )]
    fn a_poisoned_cache_lock_recovers() {
        let cache = SuggestionCache::new(2);

        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            let entries = super::write_recover(&cache.entries);
            assert!(entries.words.is_empty());
            resume_unwind(Box::new(String::from("deliberate cache poison")));
        }));

        let _panic = poisoned.expect_err("the closure deliberately poisons the cache");
        assert_eq!(
            cache.get_or_fill("fiel", &|| suggestions("file")).as_ref(),
            suggestions("file").as_ref()
        );
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn stale_flights_cannot_publish_or_abandon_another_fill() {
        let cache = SuggestionCache::new(2);
        let flight = Arc::new(SuggestionFlight::new());
        insert(&cache, "fiel", SuggestionEntry::InFlight(Arc::clone(&flight)));
        let stale = Arc::new(SuggestionFlight::new());

        cache.publish("fiel", &stale, suggestions("stale"));
        cache.abandon("fiel", &stale);
        assert_eq!(cache.len(), 1);

        cache.publish("fiel", &flight, suggestions("file"));
        let fallback = || suggestions("unexpected");
        let _probe = fallback();
        let cached = cache.get_or_fill("fiel", &fallback);
        assert_eq!(cached.as_ref(), suggestions("file").as_ref());
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn dropping_a_published_fill_does_not_abandon_it() {
        let cache = SuggestionCache::new(2);
        let flight = Arc::new(SuggestionFlight::new());
        insert_in_flight(&cache, "fiel", &flight);
        let mut pending = PendingFill::new(&cache, "fiel", Arc::clone(&flight));
        cache.publish("fiel", &flight, suggestions("file"));
        pending.published = true;

        drop(pending);

        assert!(matches!(
            &super::lock_recover(&flight.state).outcome,
            FlightOutcome::Ready(published) if published.as_ref() == suggestions("file").as_ref()
        ));
        assert_eq!(cache.len(), 1);
    }

    fn insert_in_flight(cache: &SuggestionCache, word: &str, flight: &Arc<SuggestionFlight>) {
        let mut entries = super::write_recover(&cache.entries);
        entries.clock.push_back(CompactString::new(word));
        let _previous = entries
            .words
            .insert(CompactString::new(word), super::SuggestionEntry::InFlight(Arc::clone(flight)));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn dropping_an_unpublished_fill_abandons_it() {
        let cache = SuggestionCache::new(2);
        let flight = Arc::new(SuggestionFlight::new());
        insert_in_flight(&cache, "fiel", &flight);

        drop(PendingFill::new(&cache, "fiel", Arc::clone(&flight)));

        assert!(matches!(super::lock_recover(&flight.state).outcome, FlightOutcome::Retry));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn surrounding_runs_reject_invalid_spans_and_find_joined_text() {
        assert_eq!(surrounding_run("well-known", 1, Span::new(0, 4)), None);
        assert_eq!(surrounding_run("well-known", 2, Span::new(3, 1)), None);
        assert_eq!(surrounding_run("word", 0, Span::new(5, 5)), None);
        assert_eq!(surrounding_run("word", 0, Span::new(1, 5)), None);
        assert_eq!(surrounding_run("abc def", 0, Span::new(4, 1)), None);
        assert_eq!(surrounding_run("well-known", 0, Span::new(5, 10)), Some(("well-known", 5)));
        assert_eq!(surrounding_run("brand_é!", 40, Span::new(46, 48)), Some(("brand_é", 6)));
    }

    #[test]
    fn hyphenated_identifier_parts_are_admitted_as_whole_parts_not_individual_tokens() {
        let mut allowed = crate::WordList::new();
        allowed.extend_from_text("GitHub\nbrand_name\nfooA\n").expect("word list");
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "2\nknown\nLaTeX\n").expect("dictionary"),
            Policy::builder()
                .minimum_word_length(1)
                .skip_acronyms(false)
                .allowed_words(allowed)
                .build(),
        );
        for source in [
            "pre-GitHub",
            "known-GitHub",
            "brand_name",
            "known-parse2Thing",
            "pre-fooA",
            "pre-LaTeX",
        ] {
            assert!(checker.check_at(source, 71).is_empty(), "{source}");
        }
        for (source, expected) in [
            ("pre-unknown", vec!["unknown"]),
            ("unknown-pre", vec!["unknown", "pre"]),
            ("wrold2Thing", vec!["Thing"]),
            ("pre-known unknown", vec!["unknown"]),
        ] {
            assert_eq!(
                checker.check_at(source, 71).iter().map(Misspelling::word).collect::<Vec<_>>(),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn corpus_hits_do_not_end_checking_the_rest_of_a_segment() {
        let mut corpus = Corpus::new();
        corpus.extend_from_text("fiel,file\n").expect("corpus");
        let found = checker().with_corpus(corpus).check("fiel unknown fiel");
        assert_eq!(found.iter().map(Misspelling::word).collect::<Vec<_>>(), ["fiel", "unknown", "fiel"]);
        assert_eq!(found[0].reason(), crate::SpellingReason::Correction);
        assert_eq!(found[1].reason(), crate::SpellingReason::Unknown);
        assert_eq!(found[2].expected(), Some("file"));
    }

    #[test]
    fn compound_boundaries_do_not_turn_identifier_fragments_into_standalone_prefixes() {
        let checker = checker();
        assert!(!checker.accepts_compound_part("pre", 0));
        assert!(!checker.accepts_compound_part("", 0));
        assert!(!checker.accepts_compound_part("pre-unknown", 4));
        assert!(checker.accepts_compound_part("pre-unknown", 0));
        assert!(!checker.accepts_part("unknown", false));
        assert!(checker.accepts_part("x", false));
    }

    #[test]
    fn possessive_variants_keep_the_same_stem_but_unmarked_words_do_not_have_one() {
        let checker = checker();
        for word in ["file's", "file’s", "file'S", "file’S"] {
            assert_eq!(super::possessive_stem(word), Some("file"), "{word}");
            assert!(checker.accepts(word), "{word}");
        }
        for word in ["file", "file’", "file'", "'S", "’S", "'s", "’s"] {
            assert_eq!(super::possessive_stem(word), None, "{word}");
        }
    }

    #[test]
    fn dictionary_capitalization_can_require_an_entire_acronym() {
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "1\nNASA\n").expect("dictionary"),
            Policy::builder().skip_acronyms(false).build(),
        );
        assert_eq!(
            checker.explain("nasa"),
            crate::Verdict::Miscapitalized {
                expected: String::from("NASA")
            }
        );
        assert!(matches!(checker.explain("NASA"), crate::Verdict::Known));
    }

    #[test]
    fn explanations_apply_shape_flags_only_when_enabled_and_return_dictionary_suggestions() {
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "1\nfile\n").expect("dictionary"),
            Policy::builder()
                .minimum_word_length(4)
                .skip_acronyms(false)
                .skip_words_with_digits(false)
                .build(),
        );
        assert!(matches!(checker.explain("FOOO"), crate::Verdict::Unknown { .. }));
        assert!(matches!(checker.explain("utf8"), crate::Verdict::Unknown { .. }));
        assert_eq!(checker.explain("ééé"), crate::Verdict::TooShort { min_length: 4 });
        let mut direct = Vec::new();
        checker.dictionary().suggest("fiel", 5, &mut direct);
        assert!(!direct.is_empty(), "the fixture has a dictionary correction");
        assert_eq!(checker.explain("fiel"), crate::Verdict::Unknown { suggestions: direct });
    }

    #[test]
    fn a_single_suggestion_limit_still_computes_and_caches_one_suggestion() {
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "1\nfile\n").expect("dictionary"),
            Policy::builder().maximum_suggestions(1).build(),
        );
        let mut suggestions = Vec::new();
        checker.suggest_into("fiel", &mut suggestions);
        assert_eq!(suggestions, ["file"]);
        assert_eq!(checker.suggested.len(), 1);
    }

    #[test]
    fn joined_runs_keep_underscores_and_nonzero_document_offsets() {
        assert_eq!(surrounding_run("brand_name!", 40, Span::new(46, 50)), Some(("brand_name", 6)));
        assert_eq!(surrounding_run("x brand_name!", 40, Span::new(42, 47)), Some(("brand_name", 0)));
        assert_eq!(surrounding_run("word", 40, Span::new(40, 44)), None);
    }

    #[test]
    fn cache_does_not_evict_before_capacity_and_never_admits_over_capacity_flights() {
        let cache = SuggestionCache::new(3);
        for word in ["first", "second", "third"] {
            assert_eq!(cache.get_or_fill(word, &|| suggestions(word)).as_ref(), suggestions(word).as_ref());
        }
        assert_eq!(cache.len(), 3);
        for word in ["first", "second", "third"] {
            assert_eq!(
                cache
                    .get_or_fill(word, &|| panic!("a cache below capacity must retain its entries"))
                    .as_ref(),
                suggestions(word).as_ref()
            );
        }

        let busy = SuggestionCache::new(1);
        let super::CacheAction::Fill(flight) = busy.action("busy") else {
            panic!("a free slot starts a fill");
        };
        assert!(matches!(busy.action("overflow"), super::CacheAction::Uncached));
        assert_eq!(busy.len(), 1);
        busy.publish("busy", &flight, suggestions("ready"));

        let disabled = SuggestionCache::new(0);
        assert!(matches!(disabled.action("uncached"), super::CacheAction::Uncached));
        assert_eq!(disabled.len(), 0);
    }

    #[test]
    fn eviction_spares_a_word_read_since_the_hand_last_passed() {
        let cache = SuggestionCache::new(2);
        let _ = cache.get_or_fill("one", &|| suggestions("first"));
        let _ = cache.get_or_fill("two", &|| suggestions("second"));
        let _ = cache.get_or_fill("one", &|| panic!("a cached word is not filled again"));

        let _ = cache.get_or_fill("three", &|| suggestions("third"));

        assert_eq!(cache.len(), 2);
        assert!(contains(&cache, "one"), "a read word survives the hand's first pass");
        assert!(!contains(&cache, "two"), "the unread word is the one evicted");
        assert!(contains(&cache, "three"));
    }

    #[test]
    fn eviction_removes_one_ready_word_per_insert_and_never_an_in_flight_one() {
        let cache = SuggestionCache::new(3);
        let CacheAction::Fill(busy) = cache.action("busy") else {
            panic!("a free slot starts a fill");
        };
        let _ = cache.get_or_fill("one", &|| suggestions("first"));
        let _ = cache.get_or_fill("two", &|| suggestions("second"));
        let _ = cache.get_or_fill("two", &|| panic!("a cached word is not filled again"));

        let _ = cache.get_or_fill("three", &|| suggestions("third"));

        assert_eq!(cache.len(), 3);
        assert!(matches!(entry_action(&cache, "busy"), Some(CacheAction::Wait(flight)) if Arc::ptr_eq(&flight, &busy)));
        assert!(!contains(&cache, "one"));
        assert!(contains(&cache, "two") && contains(&cache, "three"));

        for word in ["two", "three"] {
            let _ = cache.get_or_fill(word, &|| panic!("a cached word is not filled again"));
        }
        let _ = cache.get_or_fill("four", &|| suggestions("fourth"));

        assert_eq!(
            cache.len(),
            3,
            "when every ready word was read, the hand clears the marks and still evicts one"
        );
        assert!(matches!(entry_action(&cache, "busy"), Some(CacheAction::Wait(_))));
        assert!(contains(&cache, "four"));
    }

    #[test]
    fn a_fill_that_gives_up_leaves_no_entry_and_tells_waiters_to_retry() {
        let cache = SuggestionCache::new(4);
        let CacheAction::Fill(flight) = cache.action("fiel") else {
            panic!("an empty cache starts a fill");
        };

        drop(PendingFill::new(&cache, "fiel", Arc::clone(&flight)));

        assert_eq!(cache.len(), 0);
        assert!(matches!(lock_recover(&flight.state).outcome, FlightOutcome::Retry));
        assert_eq!(cache.get_or_try_fill("fiel", &|| None), None);
        assert_eq!(cache.len(), 0, "giving up through the fill path abandons the entry too");
    }

    #[test]
    fn a_published_fill_is_ready_for_its_waiters_and_for_later_callers() {
        let cache = SuggestionCache::new(4);
        let CacheAction::Fill(flight) = cache.action("fiel") else {
            panic!("an empty cache starts a fill");
        };

        cache.publish("fiel", &flight, suggestions("file"));

        assert!(
            matches!(&lock_recover(&flight.state).outcome, FlightOutcome::Ready(ready) if ready.as_ref() == suggestions("file").as_ref())
        );
        assert!(matches!(entry_action(&cache, "fiel"), Some(CacheAction::Ready(ready)) if ready.as_ref() == suggestions("file").as_ref()));

        let _ = cache.get_or_fill("nmae", &|| suggestions("name"));
        assert!(
            matches!(entry_action(&cache, "nmae"), Some(CacheAction::Ready(_))),
            "a fill publishes what it computed"
        );
    }

    #[test]
    fn memoized_checks_match_unmemoized_checks_across_repeats_and_forks() {
        let text = "fiel paris nmae file fiel pre-name pre parse_fiel";
        let fixture = || {
            WordChecker::new(
                Dictionary::new("SET UTF-8\n", "3\nfile\nname\nParis\n").expect("fixture dictionary"),
                Policy::default(),
            )
        };
        let corpus = || {
            let mut corpus = Corpus::new();
            corpus.extend_from_text("fiel,file\n").expect("fixture corpus");
            corpus
        };
        let memoized = |checker: &WordChecker, memo: &mut VerdictMemo| {
            let mut found = Vec::new();
            checker.check_memoized_into(text, 7, &mut found, &mut Vec::new(), memo);
            found
        };
        let mut memo = VerdictMemo::default();

        let base = fixture();
        for _ in 0..2 {
            assert_eq!(memoized(&base, &mut memo), base.check_at(text, 7));
        }

        let shared_fork = base.clone().with_corpus(corpus());
        assert_ne!(shared_fork.check_at(text, 7), base.check_at(text, 7), "the fork changes a verdict");
        assert_eq!(memoized(&shared_fork, &mut memo), shared_fork.check_at(text, 7));
        assert_eq!(memoized(&base, &mut memo), base.check_at(text, 7));

        let tokenizer_fork = base.with_tokenizer(Tokenizer::new().with_split_identifiers(false));
        assert_eq!(memoized(&tokenizer_fork, &mut memo), tokenizer_fork.check_at(text, 7));

        let unique = fixture();
        assert_eq!(memoized(&unique, &mut memo), unique.check_at(text, 7));
        let unique_fork = unique.with_corpus(corpus());
        assert_eq!(
            memoized(&unique_fork, &mut memo),
            unique_fork.check_at(text, 7),
            "a fork made in place is another state"
        );
    }

    #[test]
    fn repeated_findings_share_suggestions_until_one_is_reordered() {
        let checker = WordChecker::new(
            Dictionary::new("SET UTF-8\n", "3\nfile\nfeel\nfield\n").expect("fixture dictionary"),
            Policy::default(),
        );
        let mut found = checker.check("fiel fiel fiel");
        let original: Vec<String> = found[0].suggestions().map(String::from).collect();
        assert!(original.len() >= 2, "the fixture offers several suggestions: {original:?}");
        assert!(core::ptr::eq(first(&found[0]), first(&found[1])));

        found[1].rank_suggestions(|_| 0);
        assert!(
            core::ptr::eq(first(&found[1]), first(&found[2])),
            "a ranking that keeps the order keeps the sharing"
        );

        let last = original.last().cloned();
        found[0].rank_suggestions(|suggestion| usize::from(Some(suggestion) == last.as_deref()));
        assert_eq!(found[0].suggestions().next(), last.as_deref());
        assert_eq!(
            found[2].suggestions().map(String::from).collect::<Vec<_>>(),
            original,
            "reordering one finding leaves the others alone"
        );
    }

    #[test]
    fn the_memo_judges_a_word_once_and_starts_over_when_full() {
        let mut memo = VerdictMemo::default();
        let judged = Cell::new(0_usize);
        let judge = |accepted: bool| {
            judged.set(judged.get() + 1);
            accepted
        };

        assert!(!memo.accepts("fiel", || judge(false)));
        assert!(!memo.accepts("fiel", || judge(true)));
        assert!(memo.accepts("file", || judge(true)));
        assert!(memo.accepts("file", || judge(false)));
        assert_eq!(judged.get(), 2);

        for index in 2..MEMO_LIMIT {
            let _ = memo.accepts(&format!("w{index}"), || true);
        }

        assert_eq!(memo.verdicts.len(), MEMO_LIMIT);
        assert!(!memo.accepts("fiel", || judge(true)), "a full memo still answers");
        assert_eq!(judged.get(), 2);

        let _ = memo.accepts("overflow", || true);

        assert_eq!(memo.verdicts.len(), 1, "the entry that overflowed the memo is all it keeps");
        assert!(
            !memo.accepts("fiel", || judge(false)),
            "a word forgotten at the limit is judged again"
        );
        assert_eq!(judged.get(), 3);
    }

    #[test]
    fn the_memo_keeps_verdicts_and_findings_while_scoped_to_one_state() {
        let checker = checker();
        let word = Word::new("fiel", Span::new(3, 7));
        let mut memo = VerdictMemo::default();

        memo.scope_to(&checker.state);
        assert!(!memo.accepts("fiel", || false));
        let first = memo.misspelling(&word, || Rejection::Unknown(suggestions("file")));

        memo.scope_to(&checker.state);
        assert!(!memo.accepts("fiel", || panic!("a verdict reached for this state is remembered")));
        let again = memo.misspelling(&word, || panic!("a finding reached for this state is remembered"));
        assert_eq!(again, first);
        assert_eq!(again.suggestions().collect::<Vec<_>>(), ["file"]);
    }

    #[test]
    fn a_cache_with_no_room_still_answers_with_the_fill() {
        let disabled = SuggestionCache::new(0);

        assert_eq!(
            disabled.get_or_fill("fiel", &|| suggestions("file")).as_ref(),
            suggestions("file").as_ref()
        );
        assert_eq!(disabled.len(), 0);
    }

    #[test]
    fn a_full_cache_of_one_read_word_evicts_it_on_the_hands_second_pass() {
        let cache = SuggestionCache::new(1);
        let _ = cache.get_or_fill("one", &|| suggestions("first"));
        let _ = cache.get_or_fill("one", &|| panic!("a cached word is not filled again"));

        let _ = cache.get_or_fill("two", &|| suggestions("second"));

        assert!(!contains(&cache, "one"));
        assert!(contains(&cache, "two"), "the new word takes the evicted slot");
    }

    #[test]
    fn a_hand_that_finds_only_flights_leaves_the_eviction_order_unchanged() {
        let cache = SuggestionCache::new(2);
        let CacheAction::Fill(one) = cache.action("one") else {
            panic!("a free slot starts a fill");
        };
        let CacheAction::Fill(two) = cache.action("two") else {
            panic!("a free slot starts a fill");
        };
        assert!(matches!(cache.action("three"), CacheAction::Uncached));
        cache.publish("one", &one, suggestions("first"));
        cache.publish("two", &two, suggestions("second"));

        let _ = cache.get_or_fill("four", &|| suggestions("fourth"));

        assert!(!contains(&cache, "one"), "the oldest word is still the first the hand reaches");
        assert!(contains(&cache, "two") && contains(&cache, "four"));
    }

    fn first(finding: &Misspelling) -> &str {
        finding.suggestions().next().expect("the fixture offers suggestions")
    }

    fn insert(cache: &SuggestionCache, word: &str, entry: SuggestionEntry) {
        let mut entries = write_recover(&cache.entries);
        entries.clock.push_back(CompactString::new(word));
        let _ = entries.words.insert(CompactString::new(word), entry);
    }

    fn contains(cache: &SuggestionCache, word: &str) -> bool {
        read_recover(&cache.entries).words.contains_key(word)
    }

    fn entry_action(cache: &SuggestionCache, word: &str) -> Option<CacheAction> {
        read_recover(&cache.entries).words.get(word).map(SuggestionEntry::action)
    }

    fn suggestions(word: &str) -> Suggestions {
        vec![CompactString::new(word)].into()
    }
}
