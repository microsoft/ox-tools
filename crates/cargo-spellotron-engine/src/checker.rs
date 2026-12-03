// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cargo_spellotron_extract::{Segment, Suppressions, extract_into};

use crate::word_checker::VerdictMemo;
use crate::{
    CheckOptions, CheckerBuilder, Diagnostic, Dictionary, Document, Error, Language, Misspelling, SegmentKind, SpellingReason, Word,
    WordChecker,
};

/// A reusable document-level spell checker.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Checker, Dictionary, Language, SegmentKind};
///
/// # fn main() -> Result<(), cargo_spellotron_engine::Error> {
/// let dictionary = Dictionary::new("SET UTF-8\n", "3\nhello\nworld\nreads\n")?;
/// let checker = Checker::builder(dictionary)
///     .segments([SegmentKind::DocComment])
///     .build();
///
/// let source = "/// hello wrold\nfn reads() {}";
/// let diagnostics = checker.check_source(Language::Rust, source);
///
/// assert_eq!(diagnostics.len(), 1);
/// assert_eq!(diagnostics[0].word(), "wrold");
/// assert!(checker.word_checker().accepts("hello"));
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Checker {
    word_checking: Arc<WordChecker>,
    segments: Arc<[SegmentKind]>,
    replacements: Arc<BTreeMap<String, String>>,
    honor_suppressions: bool,
}

/// Reusable owned buffers for document checking.
///
/// Tokens borrow the source document and therefore cannot safely survive between calls. Every
/// other sizable buffer is owned and can be retained by a worker across documents.
///
/// See [`WordChecker::check_document_into`](crate::WordChecker::check_document_into) for usage.
#[derive(Debug, Default)]
pub struct CheckScratch {
    segments: Vec<Segment>,
    misspellings: Vec<Misspelling>,
    flagged: Vec<Misspelling>,
    // Always empty between calls; only its allocation is kept. Each call reborrows it for the
    // lifetime of its source.
    words: Vec<Word<'static>>,
    memo: VerdictMemo,
}

impl Checker {
    /// Starts building a checker over a parsed dictionary.
    ///
    /// See [`Checker`] for a complete builder example.
    #[must_use]
    pub fn builder(dictionary: Dictionary) -> CheckerBuilder {
        CheckerBuilder::new(dictionary)
    }

    /// Builds a checker directly from Hunspell `.aff` and `.dic` text.
    ///
    /// # Errors
    ///
    /// Returns an error when either dictionary document is invalid.
    ///
    /// See [`Checker`] for a builder example and [`Dictionary::new`] for dictionary construction.
    pub fn from_dictionary(aff: &str, dic: &str) -> Result<Self, Error> {
        Ok(Self::builder(Dictionary::new(aff, dic)?).build())
    }

    pub(crate) const fn from_parts(
        word_checker: Arc<WordChecker>,
        segments: Arc<[SegmentKind]>,
        replacements: Arc<BTreeMap<String, String>>,
        honor_suppressions: bool,
    ) -> Self {
        Self {
            word_checking: word_checker,
            segments,
            replacements,
            honor_suppressions,
        }
    }

    /// Checks one document.
    ///
    /// See [`Checker`] for a checking example.
    #[must_use]
    pub fn check(&self, document: Document<'_>) -> Vec<Diagnostic> {
        let options = CheckOptions::new(&self.segments)
            .with_replacements(&self.replacements)
            .honor_suppressions(self.honor_suppressions);

        self.word_checking.check_document(document, options)
    }

    /// Checks source text whose language is already known.
    ///
    /// See [`Checker`] for a checking example.
    #[must_use]
    pub fn check_source(&self, language: Language, source: &str) -> Vec<Diagnostic> {
        self.check(Document::new(language, source))
    }

    /// The lower-level word checker used by this document checker.
    ///
    /// See [`Checker`] for a checking example.
    #[must_use]
    pub fn word_checker(&self) -> &WordChecker {
        &self.word_checking
    }
}

/// Checks a document with a caller-owned word checker and borrowed options.
///
/// Most callers should use [`Checker`] or [`WordChecker::check_document`].
///
/// See [`Checker`] for a complete checking example.
#[must_use]
pub fn check_with_word_checker(word_checker: &WordChecker, document: Document<'_>, options: CheckOptions<'_>) -> Vec<Diagnostic> {
    word_checker.check_document(document, options)
}

pub fn check_document_impl(word_checker: &WordChecker, document: Document<'_>, options: CheckOptions<'_>) -> Vec<Diagnostic> {
    let mut scratch = CheckScratch::default();
    let mut diagnostics = Vec::new();

    check_document_into_impl(word_checker, document, options, &mut scratch, &mut diagnostics, |_, _| {});

    diagnostics
}

/// Checks a document into caller-owned output while reusing caller-owned scratch.
///
/// Most callers should use [`Checker`] or [`WordChecker::check_document_into`].
///
/// See [`WordChecker::check_into`] for buffer-reuse semantics and [`Checker`] for a higher-level
/// example.
pub fn check_with_word_checker_into(
    word_checker: &WordChecker,
    document: Document<'_>,
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    word_checker.check_document_into(document, options, scratch, diagnostics, observe);
}

pub fn check_document_into_impl(
    word_checker: &WordChecker,
    document: Document<'_>,
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    let source = document.source();

    // Move segments out so the rest of scratch can be borrowed mutably during iteration.
    let mut segments = core::mem::take(&mut scratch.segments);
    segments.clear();
    extract_into(document.language(), source, &mut segments);

    check_document_segments_into_impl(word_checker, source, &segments, options, scratch, diagnostics, observe);

    // #[gamma::skip(stmt.delete_assign, tag = "performance-only", reason = "Dropping the extracted segment Vec instead of restoring it only loses reusable allocation capacity. Every later call freshly extracts the same segments; there is no public segment-buffer accessor.")]
    scratch.segments = segments;
}

/// Checks pre-extracted segments of `source` into caller-owned output, reusing caller-owned scratch.
///
/// Most callers should use [`Checker`] or [`WordChecker::check_document_segments_into`].
///
/// See [`WordChecker::check_into`] for buffer-reuse semantics and [`Checker`] for a higher-level
/// example.
pub fn check_with_word_checker_segments_into(
    word_checker: &WordChecker,
    source: &str,
    segments: &[Segment],
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    word_checker.check_document_segments_into(source, segments, options, scratch, diagnostics, observe);
}

pub fn check_document_segments_into_impl(
    word_checker: &WordChecker,
    source: &str,
    segments: &[Segment],
    options: CheckOptions<'_>,
    scratch: &mut CheckScratch,
    diagnostics: &mut Vec<Diagnostic>,
    mut observe: impl FnMut(SegmentKind, &Word<'_>),
) {
    // #[gamma::skip(call.replace_with_default, call_result.default, tag = "performance-only", reason = "relabel always returns an empty Vec, so an empty default in its place only forgoes the reused allocation; check_memoized_into clears and refills the buffer before any word is read.")]
    let mut words = relabel(core::mem::take(&mut scratch.words));
    let suppressions = options.suppressions().then(|| Suppressions::scan(source));

    diagnostics.clear();

    for &segment in segments.iter().filter(|segment| options.checks(segment.kind())) {
        let text = segment_text(segment, source);

        word_checker.check_memoized_into(text, segment.span().start, &mut scratch.misspellings, &mut words, &mut scratch.memo);

        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "flagged is empty at each normal iteration boundary: it starts empty and chain(scratch.flagged.drain(..)) is fully consumed by diagnostics.extend before the next segment.")]
        scratch.flagged.clear();
        flagged_into(options.replacements(), &words, &mut scratch.flagged);
        forbidden_into(options.forbidden(), &words, &mut scratch.flagged);

        for word in words.iter().filter(|word| word_checker.policy().admits_shape(word)).filter(|word| {
            suppressions
                .as_ref()
                .is_none_or(|directives| !directives.suppresses(word.span().start, word.text()))
        }) {
            observe(segment.kind(), word);
        }

        let segment_start = segment.span().start;
        let sic = options.sic();

        diagnostics.extend(
            scratch
                .misspellings
                .drain(..)
                .chain(scratch.flagged.drain(..))
                .map(|misspelling| (segment.kind(), misspelling))
                .filter(|finding| {
                    suppressions
                        .as_ref()
                        .is_none_or(|directives| !directives.suppresses(finding.1.span().start, finding.1.word()))
                })
                .filter(|finding| !(sic && sic_suppresses(text, segment_start, &finding.1)))
                .map(|(kind, finding)| Diagnostic::new(kind, finding)),
        );
    }

    // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "relabel on the next statement drops every remaining element, so clearing first only drops them sooner.")]
    words.clear();
    // #[gamma::skip(stmt.delete_assign, call.replace_with_default, call_result.default, tag = "performance-only", reason = "Dropping the word buffer, or restoring an empty default instead of the relabeled one, only loses reusable allocation capacity; every call starts from an empty buffer either way.")]
    scratch.words = relabel(words);

    arbitrate(diagnostics);
}

/// Empties `words` and hands back its allocation under another lifetime.
///
/// An in-place collect reuses the source buffer, because both element types share one layout.
// #[gamma::skip(fn_value.empty_collection, parameter.default_shadow, tag = "performance-only", reason = "Every result of relabel is empty; Vec::new() is empty too and only forgoes reusing the input allocation, whose capacity no caller observes.")]
#[expect(
    clippy::unnecessary_filter_map,
    reason = "dropping every element is what lets the result carry an unrelated lifetime; `filter` cannot change the item type"
)]
fn relabel<'b>(words: Vec<Word<'_>>) -> Vec<Word<'b>> {
    words.into_iter().filter_map(|_| None).collect()
}

fn segment_text(segment: Segment, source: &str) -> &str {
    segment.text(source).unwrap_or_default()
}

fn flagged_into(configured: Option<&BTreeMap<String, String>>, words: &[Word<'_>], out: &mut Vec<Misspelling>) {
    if let Some(configured) = configured {
        out.extend(words.iter().filter_map(|word| {
            let replacement = replacement_for(configured, word.text())?;
            Some(Misspelling::flagged(word.text(), word.span(), replacement))
        }));
    }
}

fn forbidden_into(configured: Option<&BTreeSet<String>>, words: &[Word<'_>], out: &mut Vec<Misspelling>) {
    if let Some(configured) = configured {
        out.extend(
            words
                .iter()
                .filter(|word| is_forbidden(configured, word.text()))
                .map(|word| Misspelling::forbidden(word.text(), word.span())),
        );
    }
}

fn replacement_for<'a>(configured: &'a BTreeMap<String, String>, word: &str) -> Option<&'a str> {
    probe_exact_then_lowercase(word, |probe| configured.get(probe).map(String::as_str))
}

/// Whether `word` is forbidden, with the casing rule replacements use.
///
/// An entry that is all lowercase matches the word in any casing; an entry that carries a capital
/// must be matched exactly, so a project can forbid `Foo` without forbidding `foo`.
fn is_forbidden(configured: &BTreeSet<String>, word: &str) -> bool {
    probe_exact_then_lowercase(word, |probe| configured.contains(probe).then_some(())).is_some()
}

/// The longest ASCII word lowercased on the stack rather than in a fresh allocation.
const ASCII_PROBE_LIMIT: usize = 64;

/// Probes `lookup` with `word`, then with its lowercase form when that differs.
///
/// Nearly every word misses the exact probe, so the lowercase probe is the common one: an ASCII
/// word with no capital skips it, and an ASCII word that fits is lowercased in a stack buffer. Only
/// longer or non-ASCII words pay for [`str::to_lowercase`].
fn probe_exact_then_lowercase<T>(word: &str, mut lookup: impl FnMut(&str) -> Option<T>) -> Option<T> {
    if let Some(found) = lookup(word) {
        return Some(found);
    }

    // #[gamma::skip(cond.always_true, tag = "performance-only", reason = "For ASCII text to_lowercase equals to_ascii_lowercase, so forcing this branch probes the same lowercase form the ASCII path would, or the unchanged word that already missed when it has no capital. lookup is a pure map or set query; only the stack-buffer fast path is lost.")]
    if !word.is_ascii() {
        return lookup(&word.to_lowercase());
    }

    // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "An ASCII word without capitals lowercases to itself, so skipping this return only probes again the word that already missed; lookup is a pure map or set query.")]
    if !word.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }

    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Only the first word.len() bytes are read, and copy_from_slice overwrites all of them first; the fill value is never observed.")]
    let mut buffer = [0_u8; ASCII_PROBE_LIMIT];
    let Some(lowercase) = buffer.get_mut(..word.len()) else {
        return lookup(&word.to_ascii_lowercase());
    };
    lowercase.copy_from_slice(word.as_bytes());
    lowercase.make_ascii_lowercase();
    let lowercase = core::str::from_utf8(lowercase).expect("lowercasing ASCII bytes leaves ASCII bytes, which are valid UTF-8");

    lookup(lowercase)
}

/// Whether an editorial `[sic]` excuses this finding: either the marker follows the word, or the
/// finding is the `sic` inside the marker itself.
///
/// Only a genuine spelling verdict can be waved away this way: a configured replacement or a
/// forbidden term is project policy the author cannot annotate around. The marker may sit past
/// ordinary quote and punctuation characters, but a following lexical word ends the search so that
/// `[sic]` never reaches back over a neighbor to the word before it. The marker's own `sic` token
/// is suppressed too, so recognizing the convention does not introduce a finding of its own.
fn sic_suppresses(text: &str, segment_start: usize, finding: &Misspelling) -> bool {
    if !matches!(
        finding.reason(),
        SpellingReason::Unknown | SpellingReason::Capitalization | SpellingReason::Correction
    ) {
        return false;
    }

    let span = finding.span();
    let (Some(start), Some(end)) = (span.start.checked_sub(segment_start), span.end.checked_sub(segment_start)) else {
        return
        // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Unreachable checked_sub failure in the document pipeline: findings are built from tokens based at segment_start, and invalid segment ranges produce empty text/no findings. Both finding bounds are therefore >= segment_start.")]
        false;
    };

    if text.get(end..).is_some_and(sic_follows) {
        return true;
    }

    is_sic_marker_word(text, start, end, finding.word())
}

/// Whether `word` is the `sic` of a `[sic]` marker, bracketed immediately on both sides.
fn is_sic_marker_word(text: &str, start: usize, end: usize, word: &str) -> bool {
    word.eq_ignore_ascii_case("sic")
        && text.get(..start).and_then(|before| before.chars().next_back()) == Some('[')
        && text.get(end..).and_then(|after| after.chars().next()) == Some(']')
}

/// Whether `rest`, the text immediately after a word, is `[sic]` past only intervening punctuation.
fn sic_follows(rest: &str) -> bool {
    let mut chars = rest.chars();

    loop {
        match chars.next() {
            Some('[') => break,
            Some(character) if
            // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "Every whitespace character is already non-alphanumeric and is not underscore. Removing the whitespace disjunct leaves precisely the same accepted character set.")]
            character.is_whitespace() || (!character.is_alphanumeric() && character != '_') => {}
            // A lexical word, or the end of the text, before any bracket: nothing to attach to.
            _ => return false,
        }
    }

    matches!(chars.next(), Some('s' | 'S'))
        && matches!(chars.next(), Some('i' | 'I'))
        && matches!(chars.next(), Some('c' | 'C'))
        && chars.next() == Some(']')
}

fn arbitrate(diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.sort_by_key(|diagnostic| {
        let span = diagnostic.span();
        (span.start, span.end, spelling_precedence(diagnostic.reason()))
    });
    diagnostics.dedup_by(|right, left| right.span() == left.span());
}

const fn spelling_precedence(reason: SpellingReason) -> u8 {
    match reason {
        SpellingReason::Replacement => 0,
        SpellingReason::Forbidden => 1,
        SpellingReason::Correction => 2,
        SpellingReason::Capitalization => 3,
        SpellingReason::Unknown => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Policy, Span, WordList};

    #[test]
    fn replacement_and_forbidden_probes_keep_the_casing_rule_on_every_lowercasing_path() {
        let long_lower = "a".repeat(ASCII_PROBE_LIMIT);
        let long_upper = "A".repeat(ASCII_PROBE_LIMIT);
        let longer_lower = "b".repeat(ASCII_PROBE_LIMIT + 1);
        let longer_upper = "B".repeat(ASCII_PROBE_LIMIT + 1);
        let replacements: BTreeMap<String, String> = [
            ("colour", "color"),
            ("Exact", "exact"),
            ("école", "school"),
            (long_lower.as_str(), "fits"),
            (longer_lower.as_str(), "spills"),
        ]
        .into_iter()
        .map(|(word, replacement)| (String::from(word), String::from(replacement)))
        .collect();
        let forbidden: BTreeSet<String> = replacements.keys().cloned().collect();

        for (word, expected) in [
            ("colour", Some("color")),
            ("COLOUR", Some("color")),
            ("Colour", Some("color")),
            ("Exact", Some("exact")),
            ("exact", None),
            ("EXACT", None),
            ("ÉCOLE", Some("school")),
            ("École", Some("school")),
            ("Ecole", None),
            (long_upper.as_str(), Some("fits")),
            (longer_upper.as_str(), Some("spills")),
            ("other", None),
            ("OTHER", None),
        ] {
            assert_eq!(replacement_for(&replacements, word), expected, "{word}");
            assert_eq!(is_forbidden(&forbidden, word), expected.is_some(), "{word}");
        }
    }

    #[test]
    fn a_segment_from_another_source_has_no_text() {
        let segment = Segment::new(SegmentKind::Comment, Span::new(10, 20));

        assert_eq!(segment_text(segment, "short"), "");
    }

    #[test]
    fn a_miscapitalized_allow_listed_word_is_arbitrated_alongside_ordinary_findings() {
        let mut allowed = WordList::new();
        allowed.insert("GitHub").expect("word list entry");
        let policy = Policy::builder().allowed_words(allowed).build();
        let word_checker = WordChecker::new(Dictionary::new("SET UTF-8\n", "1\nhello\n").expect("dictionary"), policy);

        let source = "// github wrold";
        let found = check_with_word_checker(&word_checker, Document::new(Language::Rust, source), CheckOptions::default());

        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|diagnostic| {
            diagnostic.word() == "github"
                && diagnostic.reason() == SpellingReason::Capitalization
                && diagnostic.expected() == Some("GitHub")
        }));
        assert_eq!(
            [
                SpellingReason::Replacement,
                SpellingReason::Forbidden,
                SpellingReason::Correction,
                SpellingReason::Capitalization,
                SpellingReason::Unknown,
            ]
            .map(spelling_precedence),
            [0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn sic_markers_require_both_brackets_the_literal_word_and_no_intervening_identifier() {
        for (text, start, end, word, expected) in [
            ("[sic]", 1, 4, "sic", true),
            ("[SIC]", 1, 4, "SIC", true),
            ("[bad]", 1, 4, "bad", false),
            (" sic]", 1, 4, "sic", false),
            ("[sic ", 1, 4, "sic", false),
            (" sic ", 1, 4, "sic", false),
        ] {
            assert_eq!(is_sic_marker_word(text, start, end, word), expected, "{text}");
        }
        for (rest, expected) in [
            (" , ' [sIc]", true),
            ("_[sic]", false),
            ("x[sic]", false),
            ("9[sic]", false),
            (" [sii]", false),
            (" [sic!", false),
            (" [si]", false),
            (" [sick]", false),
            (" [sic", false),
            ("", false),
        ] {
            assert_eq!(sic_follows(rest), expected, "{rest:?}");
        }
    }

    #[test]
    fn reusable_document_buffers_clear_old_results_and_observe_only_admitted_shapes() {
        let word_checker = WordChecker::new(Dictionary::new("SET UTF-8\n", "1\nknown\n").expect("dictionary"), Policy::default());
        let options = CheckOptions::default();
        let mut scratch = CheckScratch::default();
        let mut diagnostics = Vec::new();
        let mut observed = Vec::new();
        let source = "// unknown\n// other";
        check_with_word_checker_into(
            &word_checker,
            Document::new(Language::Rust, source),
            options,
            &mut scratch,
            &mut diagnostics,
            |_, word| observed.push(word.text().to_owned()),
        );
        assert_eq!(diagnostics.iter().map(Diagnostic::word).collect::<Vec<_>>(), ["unknown", "other"]);
        assert_eq!(observed, ["unknown", "other"]);
        observed.clear();
        check_with_word_checker_into(
            &word_checker,
            Document::new(Language::Rust, "// known x ABC utf8"),
            options,
            &mut scratch,
            &mut diagnostics,
            |_, word| observed.push(word.text().to_owned()),
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(observed, ["known"]);
    }

    #[test]
    fn preextracted_segment_wrapper_reports_findings_and_observations() {
        let word_checker = WordChecker::new(Dictionary::new("SET UTF-8\n", "1\nknown\n").expect("dictionary"), Policy::default());
        let source = "unknown";
        let segments = [Segment::new(SegmentKind::Comment, Span::new(0, source.len()))];
        let mut diagnostics = Vec::new();
        let mut observed = Vec::new();
        check_with_word_checker_segments_into(
            &word_checker,
            source,
            &segments,
            CheckOptions::default(),
            &mut CheckScratch::default(),
            &mut diagnostics,
            |_, word| observed.push(word.text().to_owned()),
        );
        assert_eq!(diagnostics.iter().map(Diagnostic::word).collect::<Vec<_>>(), ["unknown"]);
        assert_eq!(observed, ["unknown"]);
    }
}
