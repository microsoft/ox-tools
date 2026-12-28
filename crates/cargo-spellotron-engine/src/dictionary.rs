// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use alloc::sync::Arc;
use core::fmt::{self, Debug, Formatter};
use core::ops::Deref;
use std::sync::OnceLock;

use foldhash::fast::FixedState;
use spellbook::ParseDictionaryError;

use crate::WordError;

/// The word tables' hasher, fixed so that suggestions are a pure function of the dictionary text.
///
/// The suggester ranks candidates by score alone and keeps the first ones it meets among equals,
/// in the tables' iteration order; a randomly seeded hasher would make that order, and so which
/// suggestions survive, change from one process to the next.
type Tables = spellbook::Dictionary<FixedState>;

fn parse(aff: &str, dic: &str) -> Result<Tables, ParseDictionaryError> {
    Tables::new_with_hasher(aff, dic, FixedState::default())
}

/// One or more Hunspell-format dictionaries, consulted as though they were one.
///
/// The `.aff`/`.dic` pair is the format essentially every open dictionary is published in, for
/// essentially every language. Reading it directly is what lets this project ship a dictionary
/// story that does not begin with "first install a system package".
///
/// The implementation is [`spellbook`], a pure-Rust port of Nuspell. There is no C here, no
/// `build.rs`, and nothing to find on the host at build time.
///
/// # Several languages at once
///
/// A codebase whose comments are German and whose identifiers are English is not bilingual by
/// accident, and asking it to choose one dictionary means accepting a page of false positives
/// either way. [`Dictionary::and`] adds another language, and from then on:
///
/// * **A word any of them knows is spelled correctly.** Acceptance is a union, because a word
///   that is German is a word, whichever list it came from.
/// * **Suggestions are offered in the order the languages were configured**, each language's
///   suggestions kept together, duplicates dropped, up to the caller's limit. There is no
///   sensible way to rank a German suggestion against an English one — they answer different
///   questions — so the first configured language leads, and a project that wants its own
///   language's suggestions first says so by naming it first.
///
/// # Cloning
///
/// Cloning shares the parsed tables. `spellbook` does not expose a serialized parsed form, but it
/// does support immutable shared access; keeping those tables behind an [`Arc`] is therefore the
/// safe supported reuse boundary within one process.
///
/// # Determinism
///
/// Suggestions depend only on the dictionary text, the words accepted into it, and the word being
/// corrected, so every run over the same inputs offers the same suggestions in the same order.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::Dictionary;
///
/// let aff = "SET UTF-8\n";
/// let english = "2\nhello\nworld\n";
/// let german = "1\nwelt\n";
/// let dictionary = Dictionary::new(aff, english)?.and(aff, german)?;
///
/// assert_eq!(dictionary.languages(), 2);
/// assert!(dictionary.check("welt"));
///
/// let mut suggestions = Vec::new();
/// dictionary.suggest("wrold", 3, &mut suggestions);
/// assert!(suggestions.iter().any(|word| word == "world"));
/// # Ok::<(), cargo_spellotron_engine::WordError>(())
/// ```
#[derive(Clone)]
pub struct Dictionary {
    /// Never empty: [`Dictionary::new`] puts the first one here and [`Dictionary::and`] appends.
    #[expect(
        clippy::rc_buffer,
        reason = "`Dictionary::and` needs a growable copy-on-write collection behind the shared pointer"
    )]
    inner: Arc<Vec<Inner>>,
}

/// One loaded dictionary, kept with the `.dic` text it was parsed from and an optional label.
///
/// The `.dic` text is retained so that a caller can accept a new word by naming a model word in the
/// dictionary — [`Dictionary::accept_inflections_of`] resolves that model's affix flags from this
/// text, which `spellbook` 0.4.2 exposes no getter for. Text embedded in the binary is borrowed
/// rather than copied, so retaining it costs nothing. The first model lookup sorts the text's
/// entries into a stem index, so later lookups are a binary search rather than another scan. Both
/// are shared behind an [`Arc`] so cloning stays cheap. The label names the source, so an
/// ambiguous model can be pinned to one of them.
#[derive(Clone)]
struct Inner {
    dictionary: Tables,
    dic: DicText,
    stems: Arc<OnceLock<StemIndex>>,
    label: Option<Arc<str>>,
}

/// A retained `.dic` text: borrowed when the binary embeds it, otherwise a shared copy.
#[derive(Clone)]
enum DicText {
    Embedded(&'static str),
    Shared(Arc<str>),
}

impl DicText {
    fn copy(dic: &str) -> Self {
        Self::Shared(Arc::from(dic))
    }
}

impl Deref for DicText {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Embedded(text) => text,
            Self::Shared(text) => text,
        }
    }
}

/// Every `.dic` line's stem and affix-flag field, as byte ranges into the text, sorted by stem.
///
/// The sort is stable, so the first of several lines with the same stem comes first, matching a
/// top-to-bottom scan of the text.
struct StemIndex {
    entries: Vec<StemEntry>,
}

struct StemEntry {
    stem: (usize, usize),
    flags: (usize, usize),
}

/// What accepting a word by a model word came to.
///
/// Returned rather than folded into an error because an unknown or ambiguous model is a
/// configuration mistake the caller reports in its own terms, with the file and line to hand,
/// while a genuinely malformed entry is the error.
///
/// See [`Dictionary::accept_inflections_of`] for the method that produces these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inheritance {
    /// The word was added, inheriting the model word's affix rules.
    Accepted,

    /// No loaded dictionary knows the model word.
    UnknownModel,

    /// More than one source knows the model word with different rules; one must be named.
    Ambiguous {
        /// The labels of the sources that know the model, for a message that says how to choose.
        sources: Vec<String>,
    },
}

impl Dictionary {
    /// Reads a dictionary from the contents of its `.aff` and `.dic` files.
    ///
    /// Contents rather than paths, because the caller is better placed to decide where a
    /// dictionary comes from: a file, the cache, the network, or a byte array baked into the
    /// binary. This crate does no I/O at all.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a construction and lookup example.
    pub fn new(aff: &str, dic: &str) -> Result<Self, WordError> {
        Self::labeled(aff, DicText::copy(dic), None)
    }

    /// As [`Dictionary::new`], naming the source so an ambiguous model word can be pinned to it.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a construction example.
    pub fn new_labeled(aff: &str, dic: &str, label: &str) -> Result<Self, WordError> {
        Self::labeled(aff, DicText::copy(dic), Some(label))
    }

    /// As [`Dictionary::new_labeled`], for a `.dic` text embedded in the binary, which is borrowed
    /// for the dictionary's lifetime rather than copied.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a construction example.
    pub fn new_embedded(aff: &str, dic: &'static str, label: &str) -> Result<Self, WordError> {
        Self::labeled(aff, DicText::Embedded(dic), Some(label))
    }

    fn labeled(aff: &str, dic: DicText, label: Option<&str>) -> Result<Self, WordError> {
        Ok(Self {
            inner: Arc::new(vec![inner(aff, dic, label)?]),
        })
    }

    /// Adds another language, consulted after the ones already added.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a multilingual example.
    pub fn and(self, aff: &str, dic: &str) -> Result<Self, WordError> {
        self.and_labeled_inner(aff, DicText::copy(dic), None)
    }

    /// As [`Dictionary::and`], naming the source so an ambiguous model word can be pinned to it.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a multilingual example.
    pub fn and_labeled(self, aff: &str, dic: &str, label: &str) -> Result<Self, WordError> {
        self.and_labeled_inner(aff, DicText::copy(dic), Some(label))
    }

    /// As [`Dictionary::and_labeled`], for a `.dic` text embedded in the binary, which is borrowed
    /// for the dictionary's lifetime rather than copied.
    ///
    /// # Errors
    ///
    /// Fails if the pair cannot be parsed.
    ///
    /// See [`Dictionary`] for a multilingual example.
    pub fn and_embedded(self, aff: &str, dic: &'static str, label: &str) -> Result<Self, WordError> {
        self.and_labeled_inner(aff, DicText::Embedded(dic), Some(label))
    }

    fn and_labeled_inner(mut self, aff: &str, dic: DicText, label: Option<&str>) -> Result<Self, WordError> {
        Arc::make_mut(&mut self.inner).push(inner(aff, dic, label)?);

        Ok(self)
    }

    /// Accepts `word` as though it were `model` with its affixes, if a loaded dictionary knows the
    /// model.
    ///
    /// The derived forms are exactly the ones `model`'s own affix rules generate — a product name
    /// with a noun model gains its plural, a domain verb with a verb model gains its tenses — and
    /// nothing more, so accepting a word this way is narrower than accepting arbitrary prefixes and
    /// suffixes. When several sources know the model with different rules the result is
    /// [`Inheritance::Ambiguous`] rather than a silent choice; `source` pins the resolution to the
    /// dictionary with that label.
    ///
    /// # Errors
    ///
    /// Fails only if the model's flags cannot be applied to the word, which a model drawn from the
    /// same dictionary does not do; an unknown or ambiguous model is reported through the returned
    /// [`Inheritance`] instead.
    ///
    /// See [`Dictionary`] for construction examples and [`Inheritance`] for the three outcomes.
    pub fn accept_inflections_of(&mut self, word: &str, model: &str, source: Option<&str>) -> Result<Inheritance, WordError> {
        let mut matches: Vec<(usize, String, String)> = Vec::new();
        for (index, inner) in self.inner.iter().enumerate() {
            if let Some(requested) = source
                && inner.label.as_deref() != Some(requested)
            {
                continue;
            }

            let stems = inner.stems.get_or_init(|| StemIndex::new(&inner.dic));
            if let Some(flags) = stems.flags(&inner.dic, model) {
                let label = inner.label.as_deref().map_or_else(|| format!("source {}", index + 1), String::from);
                matches.push((index, flags.to_owned(), label));
            }
        }

        let Some((index, flags, _label)) = matches.first() else {
            return Ok(Inheritance::UnknownModel);
        };

        if matches.iter().any(|(_, other, _)| other != flags) {
            let mut sources: Vec<String> = matches.iter().map(|(_, _, label)| label.clone()).collect();
            sources.dedup();
            return Ok(Inheritance::Ambiguous { sources });
        }

        let entry = if flags.is_empty() {
            word.to_owned()
        } else {
            format!("{word}/{flags}")
        };
        Arc::make_mut(&mut self.inner)[*index]
            .dictionary
            .add(&entry)
            .map_err(|error| WordError::inheritance(word, model, &error.to_string()))?;

        Ok(Inheritance::Accepted)
    }

    /// How many languages are consulted. Always at least one.
    ///
    /// See [`Dictionary`] for a multilingual example.
    #[must_use]
    pub fn languages(&self) -> usize {
        self.inner.len()
    }

    /// Whether any of the dictionaries contains `word`.
    ///
    /// See [`Dictionary`] for a lookup example.
    #[must_use]
    pub fn check(&self, word: &str) -> bool {
        self.inner.iter().any(|inner| inner.dictionary.check(word))
    }

    /// Appends up to `limit` suggested corrections for `word`.
    ///
    /// Appends rather than returns, so that a caller checking a whole file reuses one buffer.
    /// Whatever `out` already held is still there afterwards, and at most `limit` entries are
    /// added to it.
    ///
    /// See [`Dictionary`] for a suggestion example.
    pub fn suggest(&self, word: &str, limit: usize, out: &mut Vec<String>) {
        if
        // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Skipping the zero-limit return still appends zero results: the single-source path truncates to zero, and the general path checks added >= limit before any push. Only needless suggestion work is added.")]
        limit == 0 {
            return;
        }

        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Disabling the one-language/empty-output fast path uses the general path, which preserves the same ordered unique suggestions and limit. Single-source output conversions are deduplicated in either path.")]
        self.inner.len() ==
        // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "Disabling the one-language/empty-output fast path uses the general path, which preserves the same ordered unique suggestions and limit. Single-source output conversions are deduplicated in either path.")]
        1 && out.is_empty()
        {
            self.inner[0].dictionary.suggest(word, out);
            retain_first_occurrences(out);
            out.truncate(limit);
            return;
        }

        // The underlying suggester clears its buffer, so use a separate one to preserve existing entries.
        let mut found = Vec::new();
        let mut added = 0;

        for inner in self.inner.iter() {
            // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "spellbook 0.4.2 Suggester::suggest unconditionally clears out on entry, and the loop also drains found completely. The preceding found.clear() has no effect.")]
            found.clear();
            inner.dictionary.suggest(word, &mut found);

            #[expect(
                clippy::iter_with_drain,
                reason = "`found` is reused across the languages, so it must not be consumed"
            )]
            for suggestion in found.drain(..) {
                if added >= limit {
                    return;
                }

                // Deduplicate across languages.
                if !out.contains(&suggestion) {
                    out.push(suggestion);
                    added = added.saturating_add(1);
                }
            }
        }
    }
}

fn retain_first_occurrences(words: &mut Vec<String>) {
    let mut index =
    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Index zero has an empty preceding prefix, so its original iteration can only advance to index one.")]
    0;

    while index < words.len() {
        if words[..index].contains(&words[index]) {
            drop(words.remove(index));
        } else {
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            index +=
            // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            1;
        }
    }
}

/// Parses one `.aff`/`.dic` pair, keeping the `.dic` text and label for model-word resolution.
fn inner(aff: &str, dic: DicText, label: Option<&str>) -> Result<Inner, WordError> {
    Ok(Inner {
        dictionary: parse(aff, &dic).map_err(WordError::dictionary)?,
        dic,
        stems: Arc::new(OnceLock::new()),
        label: label.map(Arc::from),
    })
}

impl StemIndex {
    fn new(dic: &str) -> Self {
        let mut entries = Vec::new();
        let mut start = 0;

        for (raw, line) in dic.split_inclusive('\n').zip(dic.lines()) {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let (stem, flags) = stem_and_flags(line);
            let stem_end = start + stem.len();
            let flags_start = if flags.is_empty() { stem_end } else { stem_end + 1 };
            entries.push(StemEntry {
                stem: (start, stem_end),
                flags: (flags_start, flags_start + flags.len()),
            });
            start += raw.len();
        }

        entries.sort_by(|left, right| left.stem(dic).cmp(right.stem(dic)));

        Self { entries }
    }

    /// The affix-flag field of the first line whose stem is `model`, or `None` if none is.
    fn flags<'a>(&self, dic: &'a str, model: &str) -> Option<&'a str> {
        let first = self.entries.partition_point(|entry| entry.stem(dic) < model);
        self.entries
            .get(first)
            .filter(|entry| entry.stem(dic) == model)
            .map(|entry| &dic[entry.flags.0..entry.flags.1])
    }
}

impl StemEntry {
    fn stem<'a>(&self, dic: &'a str) -> &'a str {
        &dic[self.stem.0..self.stem.1]
    }
}

/// Splits one `.dic` line into its stem and affix-flag field.
///
/// The field is kept verbatim so it is re-encoded by exactly the affix file it came from, flag
/// encoding and `AF` aliases and all: a stem written `foo/1` where `1` is an alias hands back `1`,
/// which the same dictionary resolves the same way. Morphological data after the flags is dropped,
/// and a stem with no flags yields an empty field.
fn stem_and_flags(line: &str) -> (&str, &str) {
    let Some(delimiter) = line.find(
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "str::find and str::split use character-set membership for these array patterns; reordering their characters does not change delimiter locations or fields.")]
        ['/', ' ', '\t'],
    ) else {
        return (line, "");
    };

    let (stem, rest) = line.split_at(delimiter);
    let flags = rest.strip_prefix('/').map_or("", |flags| {
        // #[gamma::skip(fallback.unwrap_or_to_default, tag = "equivalent", reason = "str::split always yields at least one field, so next() is never None and the fallback is never used.")]
        flags
            .split(
                // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "str::find and str::split use character-set membership for these array patterns; reordering their characters does not change delimiter locations or fields.")]
                [' ', '\t'],
            )
            .next()
            .unwrap_or(flags)
    });

    (stem, flags)
}

impl Debug for Dictionary {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        // The underlying dictionaries are a few hundred thousand stems and their affix tables
        // each. Printing them would be useless in a log and ruinous in a panic message.
        f.debug_struct("Dictionary")
            .field("languages", &self.inner.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use super::{DicText, Dictionary, StemIndex, parse, retain_first_occurrences};

    fn model_flags(dic: &str, model: &str) -> Option<String> {
        StemIndex::new(dic).flags(dic, model).map(String::from)
    }

    #[test]
    fn cloning_shares_the_parsed_tables() {
        let dictionary = Dictionary::new("SET UTF-8\n", "1\nword\n").expect("dictionary");
        let cloned = dictionary.clone();

        assert!(Arc::ptr_eq(&dictionary.inner, &cloned.inner));
        assert!(cloned.check("word"));
    }

    #[test]
    fn duplicate_suggestions_keep_their_first_occurrence() {
        let mut words = vec![
            String::from("world"),
            String::from("word"),
            String::from("world"),
            String::from("word"),
            String::from("would"),
        ];

        retain_first_occurrences(&mut words);

        assert_eq!(words, ["world", "word", "would"]);
    }

    #[test]
    fn model_flags_reads_the_affix_field_and_ignores_the_rest() {
        assert_eq!(model_flags("2\nwalk/G\nrun\n", "walk"), Some(String::from("G")));
        assert_eq!(model_flags("2\nwalk/G\nrun\n", "run"), Some(String::new()));
        assert_eq!(model_flags("2\nwalk/G\nrun", "run"), Some(String::new()));
        assert_eq!(model_flags("1\nwalk/G po:verb\n", "walk"), Some(String::from("G")));
        assert_eq!(model_flags("1\nwalk/G\n", "missing"), None);
        assert_eq!(model_flags("3\nwalk/G\nwalk/H\nwalk\n", "walk"), Some(String::from("G")));
        assert_eq!(model_flags("2\nwalker/G\nwalk/H\n", "walk"), Some(String::from("H")));
        assert_eq!(model_flags("2\nwalk/G\nwal/H\n", "walk"), Some(String::from("G")));
    }

    #[test]
    fn later_model_lookups_reuse_the_index_built_by_the_first() {
        let aff = "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n";
        let mut dictionary = Dictionary::new(aff, "2\nwalk/G\ntalk\n").expect("dictionary");
        assert!(dictionary.inner[0].stems.get().is_none());
        assert_eq!(
            dictionary.accept_inflections_of("brand", "walk", None).expect("known model"),
            super::Inheritance::Accepted
        );
        let index = core::ptr::from_ref(dictionary.inner[0].stems.get().expect("built by the first lookup"));
        assert_eq!(
            dictionary.accept_inflections_of("stream", "talk", None).expect("known model"),
            super::Inheritance::Accepted
        );
        assert!(core::ptr::eq(index, dictionary.inner[0].stems.get().expect("still built")));
        assert!(dictionary.check("branding"));
        assert!(dictionary.check("stream"));
        assert!(!dictionary.check("streaming"));
    }

    #[test]
    fn embedded_text_is_borrowed_and_still_lends_model_words_their_flags() {
        static ENGLISH: &str = "2\nwalk/G\ntalk\n";
        static EXTRA: &str = "1\nstroll/G\n";
        let aff = "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n";
        let mut dictionary = Dictionary::new_embedded(aff, ENGLISH, "en")
            .expect("embedded dictionary")
            .and_embedded(aff, EXTRA, "extra")
            .expect("second embedded dictionary");
        for (inner, text) in dictionary.inner.iter().zip([ENGLISH, EXTRA]) {
            assert!(matches!(inner.dic, DicText::Embedded(kept) if core::ptr::eq(kept, text)));
        }

        assert_eq!(
            dictionary.accept_inflections_of("brand", "walk", None).expect("known model"),
            super::Inheritance::Accepted
        );
        assert_eq!(
            dictionary
                .accept_inflections_of("stream", "stroll", Some("extra"))
                .expect("known model"),
            super::Inheritance::Accepted
        );
        assert_eq!(
            dictionary
                .accept_inflections_of("market", "stroll", Some("en"))
                .expect("model lookup"),
            super::Inheritance::UnknownModel
        );
        assert_eq!(
            dictionary.accept_inflections_of("chat", "talk", Some("en")).expect("known model"),
            super::Inheritance::Accepted,
            "an embedded dictionary answers to its label"
        );
        assert!(dictionary.check("branding"));
        assert!(dictionary.check("streaming"));
        assert!(!dictionary.check("market"));
        assert!(dictionary.check("chat"));
    }

    #[test]
    fn model_flags_handle_tabs_spaces_and_windows_line_endings() {
        for (dic, expected) in [
            ("1\r\nwalk\r\n", ""),
            ("1\nwalk\r", ""),
            ("1\nwalk po:verb\n", ""),
            ("1\nwalk\tpo:verb\n", ""),
            ("1\nwalk/G\tpo:verb\n", "G"),
            ("1\nwalk/G po:verb\n", "G"),
        ] {
            assert_eq!(model_flags(dic, "walk").as_deref(), Some(expected), "{dic:?}");
        }
    }

    #[test]
    fn deduplication_also_checks_the_first_pair_and_preserves_a_unique_tail() {
        let mut words = ["world", "world", "word", "would", "would", "would", "wild"]
            .map(String::from)
            .to_vec();
        retain_first_occurrences(&mut words);
        assert_eq!(words, ["world", "word", "would", "wild"]);
    }

    #[test]
    fn inheritance_uses_the_named_source_even_when_it_is_not_first() {
        let aff = "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n";
        let mut dictionary = Dictionary::new_labeled(aff, "1\nwalk\n", "plain")
            .expect("plain dictionary")
            .and_labeled(aff, "1\nwalk/G\n", "inflected")
            .expect("inflected dictionary");
        assert_eq!(
            dictionary
                .accept_inflections_of("brand", "walk", Some("inflected"))
                .expect("valid inheritance"),
            super::Inheritance::Accepted
        );
        assert!(dictionary.check("branding"));
    }

    #[test]
    fn inheritance_keeps_first_matching_rules_and_deduplicates_ambiguous_labels() {
        let first = "SET UTF-8\nSFX G Y 1\nSFX G 0 ing .\n";
        let second = "SET UTF-8\nSFX G Y 1\nSFX G 0 ed .\n";
        let mut agreed = Dictionary::new(first, "1\nwalk/G\n")
            .expect("first dictionary")
            .and(second, "1\nwalk/G\n")
            .expect("second dictionary");
        assert_eq!(
            agreed.accept_inflections_of("brand", "walk", None).expect("same flags"),
            super::Inheritance::Accepted
        );
        assert!(agreed.check("branding"));
        assert!(!agreed.check("branded"));

        let mut ambiguous = Dictionary::new_labeled(first, "1\nwalk/G\n", "same")
            .expect("first dictionary")
            .and_labeled(first, "1\nwalk\n", "same")
            .expect("second dictionary");
        assert_eq!(
            ambiguous.accept_inflections_of("brand", "walk", None).expect("ambiguous model"),
            super::Inheritance::Ambiguous {
                sources: vec![String::from("same")]
            }
        );
    }

    #[test]
    fn inheritance_without_flags_accepts_only_the_new_stem() {
        let mut dictionary = Dictionary::new("SET UTF-8\n", "1\nmodel\n").expect("dictionary");
        assert_eq!(
            dictionary.accept_inflections_of("brand", "model", None).expect("no flags"),
            super::Inheritance::Accepted
        );
        assert!(dictionary.check("brand"));
        assert!(!dictionary.check("brands"));
    }

    #[test]
    fn inheritance_without_model_flags_preserves_the_underlying_word_parser() {
        let aff = "SET UTF-8\nFLAG long\nSFX AB Y 1\nSFX AB 0 ing .\n";
        let dic = "1\nmodel\n";
        let mut direct = parse(aff, dic).expect("dictionary");
        direct.add("brand/AB").expect("a complete long flag is valid");
        let mut inherited = Dictionary::new(aff, dic).expect("dictionary");
        assert_eq!(
            inherited
                .accept_inflections_of("brand/AB", "model", None)
                .expect("the word parser accepts the same entry"),
            super::Inheritance::Accepted
        );
        for word in ["brand", "branding", "branded"] {
            assert_eq!(inherited.check(word), direct.check(word), "{word}");
        }

        let mut direct = parse(aff, dic).expect("dictionary");
        direct.add("brand\\").expect("a trailing backslash is valid");
        let mut inherited = Dictionary::new(aff, dic).expect("dictionary");
        assert_eq!(
            inherited
                .accept_inflections_of("brand\\", "model", None)
                .expect("the word parser accepts the same entry"),
            super::Inheritance::Accepted
        );
        assert!(inherited.check("brand\\"));
        for word in ["brand\\", "brand/", "brand"] {
            assert_eq!(inherited.check(word), direct.check(word), "{word}");
        }
    }

    #[test]
    fn zero_suggestion_limit_never_changes_a_populated_output() {
        let dictionary = Dictionary::new("SET UTF-8\n", "1\nworld\n").expect("dictionary");
        let mut out = vec![String::from("kept")];
        dictionary.suggest("wrold", 0, &mut out);
        assert_eq!(out, ["kept"]);
    }

    #[test]
    fn suggestions_are_deduplicated_after_hunspell_output_conversions() {
        let aff = "SET UTF-8\nTRY brmhat\nOCONV 1\nOCONV b r\n";
        let dic = "3\nbat\nrat\nmat\n";
        let raw = parse(aff, dic).expect("dictionary");
        let mut original = Vec::new();
        raw.suggest("hat", &mut original);
        assert!(original.iter().filter(|word| word.as_str() == "rat").count() >= 2, "{original:?}");
        let mut expected = Vec::new();
        for word in &original {
            if !expected.contains(word) {
                expected.push(word.clone());
            }
        }
        let dictionary = Dictionary::new(aff, dic).expect("dictionary");
        let mut actual = Vec::new();
        dictionary.suggest("hat", 32, &mut actual);
        assert_eq!(actual, expected);
    }

    #[test]
    fn suggestion_limits_count_exactly_the_new_entries_in_both_paths() {
        let dictionary = Dictionary::new(
            "SET UTF-8\nTRY abcdefghijklmnopqrstuvwxyz\n",
            "8\nbat\nrat\nmat\nhat\nsat\nfat\npat\nvat\n",
        )
        .expect("dictionary");
        let mut all = Vec::new();
        dictionary.suggest("cat", 32, &mut all);
        assert!(all.len() >= 3, "{all:?}");
        for initial in [vec![], vec![String::from("kept")]] {
            let mut actual = initial.clone();
            dictionary.suggest("cat", 2, &mut actual);
            let mut expected = initial;
            expected.extend(all.iter().take(2).cloned());
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn suggestions_among_equally_scored_candidates_are_the_same_for_every_load() {
        // Every stem shares only its first six letters with the misspelling, so all of them score
        // alike and the suggester keeps whichever it meets first in the tables' iteration order.
        // `MAXDIFF 10` stops it penalizing such weak matches, so several of them are offered.
        let tail = "ijklmnopqrstuvwxyz";
        let stems: Vec<String> = tail
            .chars()
            .flat_map(|first| {
                tail.chars()
                    .filter(move |&second| second != first)
                    .map(move |second| format!("abcdef{first}{second}"))
            })
            .collect();
        let dic = format!("{}\n{}\n", stems.len(), stems.join("\n"));
        let suggest = || {
            let mut out = Vec::new();
            Dictionary::new("SET UTF-8\nMAXDIFF 10\n", &dic)
                .expect("dictionary")
                .suggest("abcdefgh", 8, &mut out);
            out
        };

        let first = suggest();
        assert!(first.len() >= 2, "{first:?}");
        for _ in 0..8 {
            assert_eq!(suggest(), first);
        }
    }

    #[test]
    fn malformed_inherited_flags_return_an_error_instead_of_panicking() {
        let mut dictionary = Dictionary::new("SET UTF-8\nFLAG long\n", "1\nmodel/AB\n").expect("dictionary");
        let error = dictionary
            .accept_inflections_of("brand/XY", "model", None)
            .expect_err("an odd long-flag sequence");
        assert!(error.to_string().contains("brand/XY"), "{error}");
        assert!(!dictionary.check("brand"));
    }
}
