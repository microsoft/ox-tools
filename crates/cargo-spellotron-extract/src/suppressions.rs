// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::ops::Range;
use std::collections::{BTreeMap, BTreeSet};

use caseless::Caseless;

/// The marker a directive is written with.
const MARKER: &str = "spellotron:ignore";

/// Which findings a directive comment withdraws.
///
/// A word list is the right answer for a word that recurs; a directive is the right answer for a
/// word that appears once. Having only the former pushes one-off words into a shared list, where
/// nobody ever removes them and where they go on accepting a genuine typo years after the comment
/// that needed them was deleted.
///
/// # Writing one
///
/// A directive is the text `spellotron:ignore` anywhere in a line. It is found in the raw source
/// rather than in an extracted comment, which is what makes it work in every language the tool
/// supports — including the ones with no comment syntax at all — without a table needing to know
/// about it. The cost is that the text is recognized wherever it appears, a string literal
/// included, and that is the deliberate trade: a directive that only worked in the languages
/// someone remembered to update would be worse than useless, because its failure is silent.
///
/// | Written | Withdraws findings |
/// |---|---|
/// | `spellotron:ignore` | on the line it appears on |
/// | `spellotron:ignore-next-line` | on the following line |
/// | `spellotron:ignore-start` … `spellotron:ignore-end` | between the two, inclusive |
/// | `spellotron:ignore-file` | in the whole file |
///
/// Any of them may be followed by the words it applies to, so that a directive excusing one word
/// does not excuse a real typo sitting beside it:
///
/// ```text
/// // The Xyzzy protocol handles teh handshake.  spellotron:ignore Xyzzy
/// ```
///
/// reports `teh` and not `Xyzzy`. Naming words narrows what is withdrawn without changing how far
/// the directive reaches, so `spellotron:ignore-file Xyzzy` excuses that one word everywhere and
/// leaves the rest of the file checked. With no words after it, a directive withdraws every
/// finding in its scope, which is what all four forms mean on their own.
///
/// # Case
///
/// A word written entirely in lowercase covers the word in any casing, so `spellotron:ignore xyzzy`
/// covers `Xyzzy` and `XYZZY` as well. A word carrying a capital is covered exactly, so
/// `spellotron:ignore MacOS` says nothing about `macos`. This is the rule a word list uses, and a
/// directive that read its words differently would be a second rule to learn for no gain.
///
/// The line a directive is written on is always suppressed from the marker onward, whatever its
/// scope. Otherwise `spellotron:ignore-next-line Xyzzy` would report `Xyzzy` on the very line that
/// asked for it to be excused.
///
/// An unclosed `spellotron:ignore-start` runs to the end of the file, which is the reading that
/// cannot silently do nothing. Several directives may share a line, and each is read in turn — so
/// prose documenting a region, which names both of its ends in one sentence, does not accidentally
/// open one.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::Suppressions;
///
/// let source = "// Xyzzy and teh. spellotron:ignore Xyzzy\n";
/// let suppressions = Suppressions::scan(source);
///
/// assert!(!suppressions.is_empty());
/// assert!(suppressions.suppresses(source.find("Xyzzy").expect("word"), "Xyzzy"));
/// assert!(!suppressions.suppresses(source.find("teh").expect("word"), "teh"));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suppressions {
    /// What `ignore-file` directives withdraw, over `0..source_len`.
    file: Option<Names>,

    /// The length of the scanned source, which bounds the file scope.
    source_len: usize,

    /// The lines that line, next-line, or directive-tail scopes reach, in source order.
    lines: Vec<Line>,

    /// The `-start`/`-end` regions, ordered by start and by end alike.
    blocks: Vec<Block>,
}

/// A line some directive reaches, and what is withdrawn on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    span: Range<usize>,

    /// Where the line's first marker sits; every finding from there to the end of the line is
    /// withdrawn.
    tail: Option<usize>,

    /// What line and next-line directives withdraw across the whole line.
    names: Names,
}

/// A region between `ignore-start` and `ignore-end`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    span: Range<usize>,
    names: Names,
}

/// The words directives sharing one scope named, merged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Names {
    /// A directive named no words, so every word is withdrawn.
    every: bool,

    /// Every named word, as written.
    exact: BTreeSet<String>,

    /// The case-fold keys of the named words written without a capital.
    folded: BTreeSet<String>,
}

/// Withdraws every word, for a directive's own tail.
static EVERY: Names = Names {
    every: true,
    exact: BTreeSet::new(),
    folded: BTreeSet::new(),
};

impl Names {
    fn add(&mut self, words: Vec<String>) {
        if words.is_empty() {
            self.every = true;
        }

        for word in words {
            if !word.chars().any(char::is_uppercase) {
                let _new = self.folded.insert(case_fold_key(&word));
            }

            let _new = self.exact.insert(word);
        }
    }

    /// Whether these names cover `word` as it was written, folding it into `folded` the first time
    /// a fold is needed.
    ///
    /// The rule is the word list's: a name in lowercase covers every casing, and a name carrying a
    /// capital carries it because the capital is the point. Most words are named as they appear in
    /// prose, where the same word is capitalized at the start of a sentence and not in the middle
    /// of one, and asking for both would be a directive longer than the line it excuses.
    ///
    /// The word is folded at most once per query, and only when an exact match has failed.
    fn cover(&self, word: &str, folded: &mut Option<String>) -> bool {
        // #[gamma::skip(logical.and_remove_left, tag = "performance-only", reason = "With no folded names, contains is false whatever the key, so the guard only spares folding the word. The fold it caches is a pure function of word, so later scopes see the same key.")]
        self.every
            || self.exact.contains(word)
            || (!self.folded.is_empty() && self.folded.contains(folded.get_or_insert_with(|| case_fold_key(word)).as_str()))
    }
}

impl Suppressions {
    /// Finds every directive in `source`.
    ///
    /// See the [`Suppressions`] example for scanning and querying directives.
    #[must_use]
    pub fn scan(source: &str) -> Self {
        let mut file: Option<Names> = None;
        let mut lines: BTreeMap<usize, Line> = BTreeMap::new();
        let mut blocks: Vec<Block> = Vec::new();
        let mut open: Option<(usize, Vec<String>)> = None;
        let mut at = 0usize;
        let mut source_lines = source.split_inclusive('\n').peekable();

        while let Some(line) = source_lines.next() {
            let line_end = at.saturating_add(line.len());
            let next_end = source_lines.peek().map_or(line_end, |next| line_end.saturating_add(next.len()));

            // Every marker on the line, not just the first: prose that documents the directives
            // writes `-start` and `-end` on one line, and reading only the first would open a
            // region that swallows the rest of the file.
            let found: Vec<(usize, usize, Scope)> = line
                .match_indices(MARKER)
                .filter_map(|(offset, _)| {
                    let (length, scope) = directive_at(
                        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "line.match_indices(MARKER) returns only in-bounds UTF-8 match offsets; slicing line.get(offset..) cannot fail.")]
                        line.get(offset..)?,
                    )?;
                    Some((offset, offset.saturating_add(length), scope))
                })
                .collect();

            for (which, &(offset, after, scope)) in found.iter().enumerate() {
                let marker_at = at.saturating_add(offset);

                // A directive's words stop at the next marker, so that one directive does not read
                // the next one's text as a word it was asked to excuse.
                let until = found.get(which.saturating_add(1)).map_or(line.len(), |&(next, _, _)| next);
                let words = words(line.get(after..until).unwrap_or_default());

                // Everything from the marker to the end of the line belongs to the directive, and
                // is never checked. It has to be unconditional: a directive that named a word
                // would otherwise report its own marker, and one that named none would still
                // report whatever a language wrote after it to close the comment.
                let this_line = line_at(&mut lines, at..line_end);
                let _first = this_line.tail.get_or_insert(marker_at);

                match scope {
                    Scope::Line => this_line.names.add(words),
                    Scope::NextLine => {
                        if next_end > line_end {
                            line_at(&mut lines, line_end..next_end).names.add(words);
                        }
                    }
                    Scope::File => file.get_or_insert_with(Names::default).add(words),
                    Scope::Start => {
                        // A second `-start` before the first is closed extends the region rather
                        // than nesting, since a region has nothing to nest.
                        if open.is_none() {
                            open = Some((at, words));
                        }
                    }
                    Scope::End => {
                        if let Some((start, words)) = open.take() {
                            close(&mut blocks, start..line_end, words);
                        }
                    }
                }
            }

            at = line_end;
        }

        // An unclosed region runs to the end of the file, which is the reading that cannot
        // silently do nothing.
        if let Some((start, words)) = open {
            close(&mut blocks, start..source.len(), words);
        }

        Self {
            file,
            source_len: source.len(),
            lines: lines.into_values().collect(),
            blocks,
        }
    }

    /// Whether a finding for `word` at `offset` has been withdrawn.
    ///
    /// A region that names no words withdraws every finding within it; one that names words
    /// withdraws only those, matched as [`Suppressions`] describes.
    ///
    /// See the [`Suppressions`] example for word-specific suppression.
    #[must_use]
    pub fn suppresses(&self, offset: usize, word: &str) -> bool {
        let mut folded = None;

        self.covering(offset).any(|names| names.cover(word, &mut folded))
    }

    /// Whether the source held no directives at all, which is the usual case.
    ///
    /// See the [`Suppressions`] example for checking a scan result.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.file.is_none() && self.blocks.is_empty()
    }

    /// The names of every scope reaching `offset`.
    ///
    /// Lines are disjoint and blocks are ordered by both ends, so both are found by binary search,
    /// and at most a handful of scopes reach any one offset however many directives the source
    /// holds.
    fn covering(&self, offset: usize) -> impl Iterator<Item = &Names> {
        let file = self.file.as_ref().filter(|_| offset < self.source_len);

        let line = self
            .lines
            .partition_point(|line| line.span.start <= offset)
            .checked_sub(1)
            .and_then(|index| self.lines.get(index))
            .filter(|line| line.span.contains(&offset));
        let tail = line.filter(|line| line.tail.is_some_and(|tail| tail <= offset)).map(|_| &EVERY);
        let line = line.map(|line| &line.names);

        let first = self.blocks.partition_point(|block| block.span.end <= offset);
        let blocks = self
            .blocks
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(move |block| block.span.start <= offset)
            .map(|block| &block.names);

        tail.into_iter().chain(line).chain(file).chain(blocks)
    }
}

/// The entry for the line spanning `span`, created empty if no directive has reached it yet.
fn line_at(lines: &mut BTreeMap<usize, Line>, span: Range<usize>) -> &mut Line {
    lines.entry(span.start).or_insert_with(|| Line {
        span,
        tail: None,
        names: Names::default(),
    })
}

/// Records a closed region, merging it into the previous one when both cover the same span.
///
/// Regions open one at a time, so each starts no earlier and ends no earlier than the one before
/// it. Several opened and closed on one line share that line's span, and merging them keeps the
/// number of regions reaching any offset small.
fn close(blocks: &mut Vec<Block>, span: Range<usize>, words: Vec<String>) {
    if let Some(last) = blocks.last_mut()
        && last.span == span
    {
        last.names.add(words);
        return;
    }

    let mut names = Names::default();
    names.add(words);
    blocks.push(Block { span, names });
}

/// Produces the Unicode Default Case Folding key used by directive word matching.
fn case_fold_key(text: &str) -> String {
    text.chars().default_case_fold().collect()
}

/// How far a directive reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Line,
    NextLine,
    File,
    Start,
    End,
}

/// Reads a directive token at the start of `rest`.
fn directive_at(rest: &str) -> Option<(usize, Scope)> {
    for (token, scope) in
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "Reversing the token array does not change recognized directives. The boundary predicate rejects alphanumeric, underscore, and hyphen continuations, so the bare ignore token cannot accept any longer ignore-* token. The remaining suffixes are distinct and none prefixes another accepted token. Token order is redundant with this guard.")]
        [
            ("spellotron:ignore-next-line", Scope::NextLine),
            ("spellotron:ignore-start", Scope::Start),
            ("spellotron:ignore-file", Scope::File),
            ("spellotron:ignore-line", Scope::Line),
            ("spellotron:ignore-end", Scope::End),
            (MARKER, Scope::Line),
        ]
    {
        if let Some(tail) = rest.strip_prefix(token)
            && tail
                .chars()
                .next()
                .is_none_or(|character| !character.is_alphanumeric() && character != '_' && character != '-')
        {
            return Some((token.len(), scope));
        }
    }

    None
}

/// The words named after a directive.
///
/// A trailing comment terminator is not one of them: `/* spellotron:ignore Xyzzy */` names `Xyzzy`,
/// and a reader who had to write the directive last on the line to avoid naming `*/` would find
/// that out by the directive silently not working. Punctuation is stripped from each end of a word
/// and anything with no letter or digit left in it is dropped, which is what rules out `-->` —
/// whose dashes are legitimate *inside* a word and so cannot simply be trimmed away.
fn words(tail: &str) -> Vec<String> {
    tail.split(|c: char| c.is_whitespace() || c == ',')
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '\''))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::Suppressions;

    /// The most scopes that can reach one offset: a directive's tail, its line, the file, and a
    /// region ending on the line, one spanning just the line, and one starting on it.
    const MOST_SCOPES: usize = 6;

    #[test]
    fn a_lookup_visits_a_bounded_number_of_scopes_however_many_directives_there_are() {
        let mut source = String::from("// spellotron:ignore-file Xyzzy\n");
        for line in 0..10_000 {
            match line % 4 {
                0 => source.push_str("teh spellotron:ignore-next-line alpha\n"),
                1 => source.push_str("teh spellotron:ignore beta\n"),
                2 => source.push_str("teh spellotron:ignore-start gamma spellotron:ignore-end\n"),
                _ => source.push_str("teh\n"),
            }
        }
        let suppressions = Suppressions::scan(&source);

        for offset in (0..=source.len()).step_by(97) {
            let visited = suppressions.covering(offset).count();
            assert!(visited <= MOST_SCOPES, "{visited} scopes reach {offset}");
        }

        let deep = source.len() / 2;
        let line_start = source
            .get(..deep)
            .and_then(|before| before.rfind('\n'))
            .map_or(0, |newline| newline + 1);
        assert!(suppressions.suppresses(line_start, "Xyzzy"));
        assert!(!suppressions.suppresses(line_start, "unrelated"));
    }

    #[test]
    fn regions_opened_and_closed_on_one_line_count_as_one_scope() {
        let source = "teh spellotron:ignore-start a spellotron:ignore-end ".repeat(1_000) + "\nteh\n";
        let suppressions = Suppressions::scan(&source);

        assert!(suppressions.covering(0).count() <= MOST_SCOPES);
        assert!(suppressions.suppresses(0, "a"));
        assert!(!suppressions.suppresses(0, "teh"));
        assert!(!suppressions.suppresses(source.len() - 2, "a"));
    }
}
