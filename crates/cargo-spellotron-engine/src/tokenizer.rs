// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::iter;

use memchr::{memchr, memchr3};
use rustc_hash::FxHashMap;
use unicode_segmentation::UnicodeSegmentation;

use crate::{Span, Word};

/// Splits text into the words a dictionary can be asked about.
///
/// This is where a code spell checker earns or loses its reputation, because the dictionary is
/// blameless: it will faithfully report that `getUserId`, `https://example.com/foo`, and `0xdeadbeef`
/// are not words. Everything that makes checking source code tolerable happens here, in two moves.
///
/// **Chunks that are not prose are dropped whole.** A run of non-whitespace containing `://`, an
/// `@`, or a path separator is a URL, an address, or a path. Its component parts are not words that
/// were spelled wrongly, they are not words at all, and no suggestion offered for them could ever
/// be applied.
///
/// **Identifiers are broken apart.** `getUserId` is three words, `HTTPServer` is two, and
/// `parse_aff_file` is three. Without this, checking code means either drowning in false positives
/// or skipping identifiers entirely — and identifiers are where the typos that survive review live,
/// because a misspelled name is copied, not corrected.
///
/// **Text between backticks is code, not prose.** A developer who writes `` `serde_json` `` in a
/// comment has already said that it is a name rather than a word, and a checker that argues with
/// them is a checker that gets configured away. The same rule covers fenced blocks, since a fence
/// is only a longer run of the same character.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::Tokenizer;
///
/// let tokenizer = Tokenizer::new();
/// let words = tokenizer.tokenize("parse_file with `serde_json`", 20);
///
/// let text: Vec<_> = words.iter().map(|word| word.text()).collect();
/// assert_eq!(text, ["parse", "file", "with"]);
/// assert_eq!(words[0].span().start, 20);
///
/// let unsplit = tokenizer
///     .with_split_identifiers(false)
///     .tokenize("parseFile", 0);
/// assert_eq!(unsplit[0].text(), "parseFile");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tokenizer {
    split_identifiers: bool,
    skip_code_spans: bool,
}

impl Tokenizer {
    /// Creates a tokenizer that breaks identifiers into their component words.
    ///
    /// See [`Tokenizer`] for a tokenization example.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            split_identifiers: true,
            skip_code_spans: true,
        }
    }

    /// Sets whether identifiers are broken apart at case and underscore boundaries.
    ///
    /// Turning this off is for checking prose that happens to contain deliberate mixed case —
    /// brand names such as `iPhone` or `LaTeX` — where splitting produces two fragments neither of
    /// which is a word.
    ///
    /// See [`Tokenizer`] for an identifier-splitting example.
    #[must_use]
    pub const fn with_split_identifiers(mut self, split: bool) -> Self {
        self.split_identifiers = split;
        self
    }

    /// Sets whether text between matching runs of backticks is skipped.
    ///
    /// Turning this off is for text where a backtick is an ordinary character rather than markup,
    /// such as a shell script that quotes with them.
    ///
    /// See [`Tokenizer`] for the default code-span behavior.
    #[must_use]
    pub const fn with_skip_code_spans(mut self, skip: bool) -> Self {
        self.skip_code_spans = skip;
        self
    }

    /// Tokenizes `text`, returning words whose spans are relative to `base`.
    ///
    /// `base` is the offset of `text` within the file it came from, so that a word found inside an
    /// extracted comment still points at the right byte of the original source.
    ///
    /// See [`Tokenizer`] for token and span examples.
    #[must_use]
    pub fn tokenize(self, text: &str, base: usize) -> Vec<Word<'_>> {
        let mut words = Vec::new();
        self.tokenize_into(text, base, &mut words);
        words
    }

    /// Tokenizes into a reusable buffer.
    ///
    /// The method appends words from `text` to `words`, allowing callers checking many spans to
    /// reuse one allocation. See [`Tokenizer::tokenize`] for the returned-buffer form and
    /// [`Tokenizer`] for tokenization semantics.
    pub fn tokenize_into<'a>(self, text: &'a str, base: usize, words: &mut Vec<Word<'a>>) {
        if
        // #[gamma::skip(logical.and_remove_right, tag = "performance-only", reason = "Scanning for code regions even without any backtick visits the whole source once and recursively tokenizes it with skip_code_spans=false. Output and spans are unchanged.")]
        self.skip_code_spans && text.contains('`') {
            for_each_prose_region(text, &mut |offset, region| {
                self.with_skip_code_spans(false)
                    .tokenize_into(region, base.saturating_add(offset), words);
            });

            return;
        }

        for (offset, chunk) in non_whitespace_chunks(text) {
            self.tokenize_chunk(chunk, base.saturating_add(offset), words);
        }
    }

    /// Tokenizes one run of non-whitespace text that starts at `at`.
    fn tokenize_chunk<'a>(self, chunk: &'a str, at: usize, words: &mut Vec<Word<'a>>) {
        if is_not_prose(chunk) {
            return;
        }

        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "AsciiWordBounds reproduces Unicode word segmentation exactly on ASCII text, which a differential test against split_word_bound_indices checks, so always taking the Unicode segmenter changes only speed.")]
        chunk.is_ascii() {
            for (inner, segment) in AsciiWordBounds::new(chunk) {
                self.tokenize_segment(segment, at.saturating_add(inner), words);
            }
        } else {
            for (inner, segment) in chunk.split_word_bound_indices() {
                self.tokenize_segment(segment, at.saturating_add(inner), words);
            }
        }
    }

    /// Emits the words of one word-boundary segment that starts at `at`.
    fn tokenize_segment<'a>(self, segment: &'a str, at: usize, words: &mut Vec<Word<'a>>) {
        let (start, trimmed) = trim_apostrophes(segment);

        if !starts_a_word(trimmed) {
            return;
        }

        // Unicode's word boundaries join letters across a full stop, so `build.rs` and
        // `checker.check` arrive here whole. They are dotted names, not words, and no suggestion
        // offered for them could be applied.
        if trimmed.contains('.') {
            return;
        }

        let at = at.saturating_add(start);

        if self.split_identifiers {
            split_identifier(trimmed, at, words);
        } else {
            words.push(Word::new(trimmed, Span::new(at, at.saturating_add(trimmed.len()))));
        }
    }
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

/// Yields each run of non-whitespace text, with its byte offset.
///
/// This is `split_whitespace` with the offsets kept. The offsets are what every span downstream is
/// built on, and recovering them afterwards by searching for the chunk would find the wrong
/// occurrence of any chunk that appears twice in a line. Whitespace is `char::is_whitespace`
/// throughout, so an ASCII byte is classified without decoding and the result never depends on
/// whether some other part of the text happens to be ASCII.
fn non_whitespace_chunks(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut at = 0usize;

    iter::from_fn(move || {
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "at is zero or the end of the previous chunk, a character boundary no further than text.len(), so text.get(at..) is always Some.")]
        let start = at.saturating_add(whitespace_prefix(text.get(at..)?));
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "start is at plus the byte length of a whitespace prefix of text[at..], so it is a character boundary within text and text.get(start..) is always Some.")]
        let rest = text.get(start..)?;
        let end = start.saturating_add(rest.find(char::is_whitespace).unwrap_or(rest.len()));

        // #[gamma::skip(stmt.delete_assign, assign_value.default, tag = "outofmem", reason = "Not moving the cursor to the end of the chunk yields the same chunk forever, so callers collect words until memory runs out.")]
        at = end;
        // #[gamma::skip(relational.lt_to_le, tag = "timeout", reason = "Accepting an empty chunk at the end of the text yields it forever instead of ending the iterator, so tokenization never finishes.")]
        (start < end).then(|| {
            (
                start,
                text.get(start..end)
                    .expect("chunk bounds are character boundaries from str searches"),
            )
        })
    })
}

/// The byte length of the whitespace that `text` starts with.
fn whitespace_prefix(text: &str) -> usize {
    text.len().saturating_sub(text.trim_start_matches(char::is_whitespace).len())
}

/// Visits the stretches of `text` that are outside backticks, with their byte offsets.
///
/// A run of *n* backticks is closed by the next run of exactly *n*, which is `CommonMark`'s rule for
/// inline code and, because a fence is a run of three, covers fenced blocks as well. A run with no
/// closing partner is an ordinary character rather than markup, so the text after it is prose.
///
/// Every run is paired with its closer in one right-to-left pass, so the work is linear in the
/// text however many unmatched runs it holds.
fn for_each_prose_region<'a>(text: &'a str, visit: &mut impl FnMut(usize, &'a str)) {
    let runs = backtick_runs(text);
    let closers = next_run_of_same_length(&runs);
    let mut cursor = 0usize;
    let mut index = 0usize;

    while let Some(&(open, ticks)) = runs.get(index) {
        let Some(close) = closers.get(index).copied().flatten() else {
            // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not stepping past an unmatched backtick run revisits it forever, so any text with an unmatched run never finishes tokenizing.")]
            index = index.saturating_add(1);
            continue;
        };

        visit(cursor, text.get(cursor..open).expect("runs are found in ascending order and the cursor sits just past an earlier closing run, so cursor <= open, and backticks are ASCII, so both are character boundaries"));

        let &(start, _) = runs
            .get(close)
            .expect("closer indices come from next_run_of_same_length over these runs");
        cursor = start.saturating_add(ticks);
        index = close.saturating_add(1);
    }

    visit(cursor, text.get(cursor..).expect("the cursor is zero or just past a closing run of ASCII backticks within the text, so it is a character boundary no further than the end"));
}

/// The start and length of every maximal run of backticks in `text`, in order.
fn backtick_runs(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut runs = Vec::new();
    let mut at = 0usize;

    // #[gamma::skip(expr.increment, tag = "outofmem", reason = "Searching from one byte past the cursor misplaces each run's start, so its counted length can be zero and the cursor stops advancing while runs are pushed until memory runs out.")]
    while let Some(found) = bytes.get(at..).and_then(|rest| memchr(b'`', rest)) {
        let start = at.saturating_add(found);
        // #[gamma::skip(relational.eq_to_ne, literal.byte_to_distinct, literal.byte_to_nul, tag = "outofmem", reason = "Counting anything other than the backticks at a found backtick gives a zero-length run, so the cursor stops advancing and runs are pushed until memory runs out.")]
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "start is the offset of a backtick memchr found in bytes, so bytes.get(start..) is always Some and the fallback is never used.")]
        let length = bytes
            .get(start..)
            .map_or(0, |rest| rest.iter().take_while(|&&byte| byte == b'`').count());

        runs.push((start, length));
        // #[gamma::skip(stmt.delete_assign, assign_value.default, tag = "outofmem", reason = "Not moving the cursor past the run finds the same run again, pushing it until memory runs out.")]
        at = start.saturating_add(length);
    }

    runs
}

/// For each run, the index of the next run of exactly the same length, if any.
fn next_run_of_same_length(runs: &[(usize, usize)]) -> Vec<Option<usize>> {
    let mut latest: FxHashMap<usize, usize> = FxHashMap::default();
    let mut closers = vec![None; runs.len()];

    // #[gamma::skip(iter.remove_rev, tag = "timeout", reason = "A forward pass pairs each run with an earlier run of the same length, so the prose scan jumps backwards to that closer and loops forever.")]
    for (index, &(_, length)) in runs.iter().enumerate().rev() {
        if let Some(closer) = closers.get_mut(index) {
            *closer = latest.insert(
                // #[gamma::skip(expr.decrement, expr.increment, tag = "equivalent", reason = "The length is only a map key, and every run is inserted and looked up through the same shifted key. Shifting all keys by one keeps distinct lengths distinct (runs are at least one backtick long, so length - 1 cannot underflow), so each run still finds the next run of the same length.")]
                length, index,
            );
        }
    }

    closers
}

/// Unicode word-boundary classes of the ASCII characters that can take part in a word.
///
/// These are the Unicode `Word_Break` property values restricted to ASCII. Whitespace never
/// reaches this classification, and the double quote joins only Hebrew letters, which ASCII text
/// cannot contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsciiBreak {
    /// `ALetter`.
    Letter,
    /// `Numeric`.
    Digit,
    /// `ExtendNumLet`: the underscore.
    Connector,
    /// `MidLetter`: the colon.
    MidLetter,
    /// `MidNum`: the comma and the semicolon.
    MidNum,
    /// `MidNumLet` and `Single_Quote`: the full stop and the apostrophe.
    MidNumLet,
    /// Everything else, which is a segment of its own.
    Other,
}

impl AsciiBreak {
    const fn of(byte: u8) -> Self {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' => Self::Letter,
            b'0'..=b'9' => Self::Digit,
            b'_' => Self::Connector,
            b':' => Self::MidLetter,
            b',' | b';' => Self::MidNum,
            b'.' | b'\'' => Self::MidNumLet,
            _ => Self::Other,
        }
    }

    /// Whether two adjacent characters of these classes always share a segment.
    const fn joins(self) -> bool {
        matches!(self, Self::Letter | Self::Digit | Self::Connector)
    }

    /// Whether `self` between `before` and `after` keeps them in one segment.
    const fn bridges(self, before: Self, after: Self) -> bool {
        match (before, after) {
            (Self::Letter, Self::Letter) => matches!(self, Self::MidLetter | Self::MidNumLet),
            (Self::Digit, Self::Digit) => matches!(self, Self::MidNum | Self::MidNumLet),
            _ => false,
        }
    }
}

/// The Unicode word-boundary segments of ASCII text, without decoding it.
///
/// This is `split_word_bound_indices` for the one case that dominates source code. Letters, digits,
/// and underscores always join; a colon, full stop, or apostrophe joins two letters; and a comma,
/// semicolon, full stop, or apostrophe joins two digits. Every other character is a segment by
/// itself.
struct AsciiWordBounds<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> AsciiWordBounds<'a> {
    /// Segments `text`, which the caller has checked is ASCII.
    const fn new(text: &'a str) -> Self {
        Self { text, at: 0 }
    }
}

impl<'a> Iterator for AsciiWordBounds<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.text.as_bytes();
        let start = self.at;
        let mut previous = AsciiBreak::of(*bytes.get(start)?);
        // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "A zero-width first segment leaves the cursor in place on a character that joins nothing, so the iterator yields an empty segment there forever.")]
        let mut end = start.saturating_add(1);

        if previous.joins() {
            while let Some(&byte) = bytes.get(end) {
                let current = AsciiBreak::of(byte);

                if current.joins() {
                    previous = current;
                    // #[gamma::skip(stmt.delete_assign, literal.int_decrement, tag = "timeout", reason = "Not advancing past a joining character re-examines it forever, so segmentation never finishes.")]
                    end = end.saturating_add(1);
                    continue;
                }

                let Some(&after) = bytes.get(end.saturating_add(1)) else {
                    // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing without advancing re-examines the same final character forever.")]
                    break;
                };
                let after = AsciiBreak::of(after);

                if !current.bridges(previous, after) {
                    // #[gamma::skip(loop.break_to_continue, tag = "timeout", reason = "Continuing without advancing re-examines the same non-bridging character forever.")]
                    break;
                }

                // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "A bridge only succeeds between two letters or two digits, so after already has the class previous holds.")]
                previous = after;
                // #[gamma::skip(stmt.delete_assign, literal.int_to_zero, tag = "timeout", reason = "Not advancing over a bridged pair re-examines it forever, so segmentation never finishes.")]
                // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "Stepping over only the bridge leaves the character after it next; it has a joining class, so the following iteration consumes it as a join with the same class and the segment ends at the same offset.")]
                end = end.saturating_add(2);
            }
        }

        // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "Not moving the cursor past the segment yields the same segment forever, so callers collect segments until memory runs out.")]
        self.at = end;

        Some((
            start,
            self.text
                .get(start..end)
                .expect("the caller passes ASCII text, so every byte offset is a character boundary"),
        ))
    }
}

/// Whether a chunk should be dropped whole rather than tokenized.
fn is_not_prose(chunk: &str) -> bool {
    // `://` needs no test of its own, since every chunk containing it contains a `/`.
    if memchr3(b'@', b'/', b'\\', chunk.as_bytes()).is_some() || chunk.starts_with("www.") {
        return true;
    }

    // A hexadecimal literal is made of letters that are not words. `0xdeadbeef` would otherwise
    // tokenize into `xdeadbeef`, which no dictionary knows and no suggestion can fix.
    if chunk.starts_with("0x") || chunk.starts_with("0X") {
        return true;
    }

    !chunk.chars().any(char::is_alphabetic)
}

/// Whether a segment begins a word, as opposed to being punctuation or a number.
fn starts_a_word(segment: &str) -> bool {
    segment.chars().next().is_some_and(char::is_alphabetic)
}

/// Strips leading and trailing apostrophes, returning the offset of what is left and the text.
///
/// An apostrophe inside a word, as in `word's`, is part of it, but one at the edge is punctuation.
/// Unicode word boundaries usually split edge apostrophes off already; the exceptions are a
/// trailing apostrophe after a Hebrew letter (`שלום'`) and an apostrophe followed by a combining
/// mark, which arrive attached to the segment.
fn trim_apostrophes(segment: &str) -> (usize, &str) {
    let is_apostrophe = |c: char| c == '\'' || c == '\u{2019}';

    let front = segment.trim_start_matches(is_apostrophe);
    let offset = segment.len().saturating_sub(front.len());

    (offset, front.trim_end_matches(is_apostrophe))
}

/// Splits an identifier into its component words.
///
/// Underscores are handled here rather than left to the segmenter because Unicode's word
/// boundaries deliberately treat `_` as a joiner: `parse_aff_file` is one Unicode word, which is
/// right for a programming language identifier and wrong for a dictionary lookup.
fn split_identifier<'a>(text: &'a str, base: usize, words: &mut Vec<Word<'a>>) {
    let mut start = 0usize;

    for (index, c) in text.char_indices() {
        if c == '_' {
            split_case_boundaries(text, start, index, base, words);
            start = index.saturating_add(c.len_utf8());
        }
    }

    split_case_boundaries(text, start, text.len(), base, words);
}

/// Splits `text[start..end]` at case boundaries, pushing each component word.
fn split_case_boundaries<'a>(text: &'a str, start: usize, end: usize, base: usize, words: &mut Vec<Word<'a>>) {
    let part = text.get(start..end).unwrap_or_default();

    let base = base.saturating_add(start);
    let mut word_start = 0usize;
    let mut previous: Option<char> = None;
    let mut chars = part.char_indices().peekable();

    while let Some((index, current)) = chars.next() {
        let following = chars.peek().map(|&(_, c)| c);

        if let Some(previous) = previous
            &&
            // #[gamma::skip(relational.gt_to_ge, tag = "equivalent", reason = "Whenever previous is Some, index is strictly later than word_start: both start at zero and word_start changes only to the current index before advancing to the next nonempty character. > and >= are equivalent here.")]
            index > word_start
            && is_case_boundary(previous, current, following)
        {
            push_word(part, word_start, index, base, words);
            word_start = index;
        }

        previous = Some(current);
    }

    push_word(part, word_start, part.len(), base, words);
}

/// Whether a word boundary falls immediately before `current`.
///
/// Two rules, which between them cover every casing convention in use:
///
/// * a lowercase-to-uppercase transition ends a word — `getUser` is `get` then `User`;
/// * within a run of capitals, the last one belongs to the following word — `HTTPServer` is `HTTP`
///   then `Server`, not `HTTPS` then `erver`.
const fn is_case_boundary(previous: char, current: char, following: Option<char>) -> bool {
    if !current.is_uppercase() {
        return false;
    }

    !previous.is_uppercase() || matches!(following, Some(character) if character.is_lowercase())
}

/// Pushes `text[start..end]` as a word, skipping anything that is not one.
fn push_word<'a>(text: &'a str, start: usize, end: usize, base: usize, words: &mut Vec<Word<'a>>) {
    let slice = text.get(start..end).unwrap_or_default();

    if !starts_a_word(slice) {
        return;
    }

    let at = base.saturating_add(start);
    words.push(Word::new(slice, Span::new(at, at.saturating_add(slice.len()))));
}

#[cfg(test)]
mod tests {
    use proptest::prelude::{prop_assert_eq, proptest};
    use proptest::test_runner::{Config, FileFailurePersistence, RngSeed};
    use unicode_segmentation::UnicodeSegmentation;

    use super::{
        AsciiWordBounds, Tokenizer, backtick_runs, for_each_prose_region, is_case_boundary, non_whitespace_chunks, push_word,
        split_case_boundaries,
    };
    use crate::{Span, Word};

    fn texts<'a>(words: &[Word<'a>]) -> Vec<&'a str> {
        words.iter().map(Word::text).collect()
    }

    fn assert_ascii_bounds_match_unicode(text: &str) {
        assert_eq!(
            AsciiWordBounds::new(text).collect::<Vec<_>>(),
            text.split_word_bound_indices().collect::<Vec<_>>(),
            "{text:?}"
        );
    }

    fn prose_regions(text: &str) -> Vec<(usize, &str)> {
        let mut regions = Vec::new();
        for_each_prose_region(text, &mut |offset, region| regions.push((offset, region)));
        regions
    }

    fn property_config() -> Config {
        let mut config = Config::with_failure_persistence(FileFailurePersistence::WithSource("proptest-regressions"));
        config.rng_seed = RngSeed::Fixed(0x5e11_0720);
        config
    }

    #[test]
    fn ascii_word_bounds_match_unicode_segmentation_for_every_short_string_over_each_break_class() {
        // One character from each ASCII word-break class, plus a second letter case and a
        // character that is a joiner only in Hebrew text.
        const ALPHABET: &[u8] = b"aZ0_:.',;-\"";
        let mut pending = vec![Vec::new()];

        while let Some(text) = pending.pop() {
            assert_ascii_bounds_match_unicode(str::from_utf8(&text).expect("the alphabet is ASCII"));

            if text.len() < 5 {
                pending.extend(ALPHABET.iter().map(|&byte| [text.as_slice(), &[byte]].concat()));
            }
        }
    }

    #[test]
    fn ascii_word_bounds_match_unicode_segmentation_for_every_ascii_character_in_every_context() {
        for byte in (0_u8..0x80).filter(|byte| !char::from(*byte).is_whitespace()) {
            let c = char::from(byte);
            for context in [
                "a{}a", "0{}0", "a{}0", "0{}a", "_{}a", "a{}_", "{}{}", "a{}", "{}a", "{}0", "a'{}a", "a{}'a",
            ] {
                assert_ascii_bounds_match_unicode(&context.replace("{}", &c.to_string()));
            }
        }
    }

    proptest! {
        #![proptest_config(property_config())]

        #[test]
        fn ascii_word_bounds_match_unicode_segmentation_on_arbitrary_ascii(text in "[!-~]{0,32}") {
            prop_assert_eq!(
                AsciiWordBounds::new(&text).collect::<Vec<_>>(),
                text.split_word_bound_indices().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn every_ascii_whitespace_character_ends_a_chunk_whatever_else_the_text_holds() {
        for separator in ['\t', '\n', '\u{b}', '\u{c}', '\r', ' '] {
            let ascii = format!("word{separator}https://x");
            let mixed = format!("{ascii} é");

            assert_eq!(texts(&Tokenizer::new().tokenize(&ascii, 0)), ["word"], "{separator:?}");
            assert_eq!(texts(&Tokenizer::new().tokenize(&mixed, 0)), ["word", "é"], "{separator:?}");
        }
    }

    #[test]
    fn edge_apostrophes_that_unicode_attaches_to_a_segment_are_trimmed() {
        assert_eq!(
            Tokenizer::new().tokenize("שלום' word", 0),
            [Word::new("שלום", Span::new(0, 8)), Word::new("word", Span::new(10, 14))]
        );
        assert_eq!(
            Tokenizer::new().tokenize("\u{2019}\u{5b0}", 0),
            [Word::new("\u{5b0}", Span::new(3, 5))]
        );
        assert_eq!(Tokenizer::new().tokenize("'\u{5b0}", 0), [Word::new("\u{5b0}", Span::new(1, 3))]);
    }

    #[test]
    fn unmatched_backtick_runs_of_distinct_lengths_leave_the_whole_text_prose() {
        let text: String = (1..=300).flat_map(|length| ["`".repeat(length), "x".to_owned()]).collect();

        assert_eq!(backtick_runs(&text).len(), 300);
        assert_eq!(prose_regions(&text), [(0, text.as_str())]);

        let ticks = "`".repeat(100_000);
        assert_eq!(backtick_runs(&ticks), [(0, 100_000)]);
        assert_eq!(prose_regions(&ticks), [(0, ticks.as_str())]);
    }

    #[test]
    fn a_backtick_run_pairs_with_the_next_run_of_its_own_length_only() {
        let text = "a ``b `c` d`` e `f` g";

        assert_eq!(backtick_runs(text), [(2, 2), (6, 1), (8, 1), (11, 2), (16, 1), (18, 1)]);
        assert_eq!(prose_regions(text), [(0, "a "), (13, " e "), (19, " g")]);
    }

    #[test]
    fn dotted_names_do_not_discard_later_words_in_the_same_chunk() {
        for (source, expected) in [
            ("build.rs,word tail", vec!["word", "tail"]),
            ("café.rs,word tail", vec!["word", "tail"]),
            ("www.host,word tail", vec!["tail"]),
            ("www.hôte,word tail", vec!["tail"]),
        ] {
            let words = Tokenizer::new().tokenize(source, 0);
            assert_eq!(words.iter().map(Word::text).collect::<Vec<_>>(), expected, "{source:?}");
        }
    }

    #[test]
    fn unicode_prose_filtering_continues_after_urls_hosts_and_dotted_names() {
        let source = "café proto://hôte www.hôte build.rs keepWord naïve xyzzy";
        for (split, expected) in [
            (true, vec!["café", "keep", "Word", "naïve", "xyzzy"]),
            (false, vec!["café", "keepWord", "naïve", "xyzzy"]),
        ] {
            let words = Tokenizer::new().with_split_identifiers(split).tokenize(source, 19);
            assert_eq!(words.iter().map(Word::text).collect::<Vec<_>>(), expected);
            for word in words {
                assert_eq!(
                    Span::new(word.span().start - 19, word.span().end - 19).slice(source),
                    Some(word.text())
                );
            }
        }
        let words = Tokenizer::new().tokenize("café\u{2003}proto://hôte\u{2003}after", 0);
        assert_eq!(words.iter().map(Word::text).collect::<Vec<_>>(), ["café", "after"]);
        let words = Tokenizer::new().tokenize("www.host word", 0);
        assert_eq!(words.iter().map(Word::text).collect::<Vec<_>>(), ["word"]);
    }

    #[test]
    fn whitespace_chunks_preserve_unicode_boundaries_and_empty_inputs() {
        for (source, expected) in [
            ("", vec![]),
            (" \t\n", vec![]),
            ("é\u{2003}word naïve", vec![(0, "é"), (5, "word"), (10, "naïve")]),
            ("word\u{2003}", vec![(0, "word")]),
        ] {
            assert_eq!(non_whitespace_chunks(source).collect::<Vec<_>>(), expected, "{source:?}");
        }
        assert_eq!(Tokenizer::new().tokenize(" \t\n", 0), [] as [Word<'_>; 0]);
        assert_eq!(Tokenizer::new().tokenize("word \t\n", 0)[0].text(), "word");
    }

    #[test]
    fn code_regions_require_exact_delimiters_and_preserve_unmatched_prefixes() {
        for (source, expected) in [
            ("`hidden` tail", vec!["tail"]),
            ("``hidden`` tail", vec!["tail"]),
            ("é `hidden` tail", vec!["é", "tail"]),
            ("`` unmatched `hidden` tail", vec!["unmatched", "tail"]),
            ("`` hidden ` inner ``` more `` tail", vec!["tail"]),
            ("`a` middle `b` tail", vec!["middle", "tail"]),
            ("`é` tail", vec!["tail"]),
            ("` hidden ``é more ` tail", vec!["tail"]),
            ("``é `hidden` tail", vec!["é", "tail"]),
        ] {
            let words = Tokenizer::new().tokenize(source, 17);
            assert_eq!(words.iter().map(Word::text).collect::<Vec<_>>(), expected, "{source}");
            for word in words {
                assert_eq!(
                    Span::new(word.span().start - 17, word.span().end - 17).slice(source),
                    Some(word.text())
                );
            }
        }
    }

    #[test]
    fn a_range_that_splits_a_character_yields_no_word_rather_than_a_panic() {
        // Both helpers slice by byte offset, so their guard is what stands between a caller that
        // hands them a bad range and a panic in the middle of checking a file.
        let mut words = Vec::new();

        split_case_boundaries("h\u{e9}llo", 0, 2, 0, &mut words);
        push_word("h\u{e9}llo", 0, 2, 0, &mut words);

        assert_eq!(words.len(), 0);

        split_case_boundaries("helloWorld", 0, "helloWorld".len(), 0, &mut words);
        push_word("word", 0, "word".len(), 0, &mut words);

        assert_ne!(words.len(), 0);
        assert!(is_case_boundary('A', 'B', Some('c')));
        assert_eq!(backtick_runs("``text"), [(0, 2)]);
    }
}
