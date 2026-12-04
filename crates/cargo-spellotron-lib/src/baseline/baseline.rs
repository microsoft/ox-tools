// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::iter::Peekable;
use core::str::MatchIndices;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::hash_map::Entry as Slot;
use std::collections::{HashMap, HashSet};
use std::fs;

use camino::{Utf8Path, Utf8PathBuf};

use super::entry::{Entry, fingerprint, line_at};
use crate::profile::relative_to;
use crate::report::Finding;
use crate::{Error, IoOperation, path};

/// Where a file's entries live, by word, then line fingerprint and occurrence.
type WordIndex = HashMap<String, HashMap<(u32, u32), usize>>;

/// The findings a project has agreed to carry.
///
/// A mature codebase gets hundreds of findings on its first run, so adopting the tool means either
/// fixing all of them before the first green build or wiring it up so that it cannot fail. Both
/// are unattractive enough that most teams do neither, which is how a checker comes to be
/// evaluated and then dropped. A baseline is the way out: freeze what is there today, fail only on
/// what is new, and work the frozen set down at leisure.
///
/// # What an entry is keyed by
///
/// The file, the word, a fingerprint of the line the word sits on, and which repeated occurrence
/// it is — deliberately **not** the line number. A line number changes under every unrelated edit
/// above it, so a baseline keyed by one is stale the moment anybody adds an import.
///
/// Keying on the line's text gives the two behaviors that make a baseline usable: moving code
/// around does not resurrect a finding, and editing the text around a misspelling does. The second
/// is the point. Touching the line is when the author is looking at it, which is exactly when they
/// should be asked about what is on it.
#[derive(Debug)]
pub struct Baseline {
    /// What the recorded paths are relative to.
    root: Utf8PathBuf,

    /// What is frozen, in the order the file listed it.
    entries: Vec<Entry>,

    /// Where each entry lives, by path, then word, then line fingerprint and occurrence, so that a
    /// finding is looked up without building an owned key.
    index: HashMap<String, WordIndex>,

    /// Whether each entry was matched by this run, so that entries nobody needs any more can be
    /// named. Atomic rather than a plain `bool` because a match is recorded through a shared
    /// reference, and because staying `Sync` leaves the option of consulting the baseline from
    /// inside the checking threads open.
    seen: Vec<AtomicBool>,
}

impl Baseline {
    /// A baseline holding nothing, which withdraws nothing.
    #[must_use]
    pub(crate) fn empty(root: Utf8PathBuf) -> Self {
        Self {
            root,
            entries: Vec::new(),
            index: HashMap::new(),
            seen: Vec::new(),
        }
    }

    /// Reads a baseline from the text of a baseline file.
    ///
    /// # Errors
    ///
    /// Fails if a line is not a baseline entry, naming `path` and the line number. A baseline that
    /// is quietly half-read is worse than one that is refused: it would withdraw some findings and
    /// not others, and nothing about the run would say which.
    pub fn parse(text: &str, path: &Utf8Path, root: Utf8PathBuf) -> Result<Self, Error> {
        let mut baseline = Self::empty(root);

        for (number, line) in text.lines().enumerate() {
            let line = line.trim();

            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let entry = Entry::parse(line).ok_or_else(|| Error::Config {
                path: path.to_owned(),
                detail: format!(
                    "line {}: expected `<path> <word> <fingerprint> [#occurrence]`, found `{line}`",
                    number + 1
                ),
            })?;

            baseline.push(entry);
        }

        Ok(baseline)
    }

    /// Reads the baseline at `path`, or nothing at all if there is no file there.
    ///
    /// A missing file is not an error, because a project that has never run `spellotron baseline`
    /// has no baseline and that is the ordinary case.
    ///
    /// # Errors
    ///
    /// Fails if the file exists and cannot be read or understood.
    pub(crate) fn load(path: &Utf8Path, root: Utf8PathBuf) -> Result<Option<Self>, Error> {
        if !path.is_file() {
            return Ok(None);
        }

        let text = fs::read_to_string(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        })?;

        Self::parse(&text, path, root).map(Some)
    }

    /// Adds one entry, keeping the lookup and the seen list in step with it.
    fn push(&mut self, entry: Entry) {
        let words = self.index.entry(entry.path.clone()).or_default();
        let keys = words.entry(entry.word.clone()).or_default();

        // A file naming the same finding twice is a file somebody merged badly, and the second
        // entry says nothing the first did not.
        if let Slot::Vacant(slot) = keys.entry((entry.fingerprint, entry.occurrence)) {
            let _index = slot.insert(self.entries.len());
            self.entries.push(entry);
            self.seen.push(AtomicBool::new(false));
        }
    }

    /// Whether a finding is new, recording it against the baseline if it is not.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn admits(&self, path: &Utf8Path, source: &str, word: &str, offset: usize) -> bool {
        use cargo_spellotron_engine::{Misspelling, SegmentKind, Span};

        let mut findings = vec![Finding::spelling(
            SegmentKind::Comment,
            Misspelling::new(word, Span::new(offset, offset + word.len()), &[]),
        )];
        self.retain_admitted(path, source, &mut findings);

        !findings.is_empty()
    }

    /// Retains only the findings the baseline admits, recording a match for each one it withdraws.
    ///
    /// Each distinct word's occurrences in `source` are scanned once, up to its last finding, when
    /// the findings are in span order, as a checked file's are; a finding before the previous one
    /// for the same word restarts that word's scan. The cost is therefore
    /// `O(source × distinct words + findings)`, without an allocation per finding.
    pub(crate) fn retain_admitted(&self, path: &Utf8Path, source: &str, findings: &mut Vec<Finding>) {
        // #[gamma::skip(cond.always_false, logical.or_remove_left, logical.or_remove_right, logical.or_to_and, tag = "equivalent", reason = "Fast path only. With no entries every index lookup misses so retain keeps every finding; with no findings retain visits nothing. Findings, seen flags and unmatched entries are identical either way.")]
        if self.entries.is_empty() || findings.is_empty() {
            return;
        }

        let normalized = path::portable(&relative_to(&self.root, path));
        let Some(words) = self.index.get(&normalized) else {
            return;
        };
        let mut scans: HashMap<&str, Occurrences<'_>> = HashMap::new();

        findings.retain(|finding| {
            let Some((word, keys)) = words.get_key_value(finding.word()) else {
                return true;
            };
            let offset = finding.span().start;
            let line = fingerprint(line_at(source, offset));
            let occurrence = scans
                .entry(word.as_str())
                .or_insert_with(|| Occurrences::new(source, word))
                .before(offset, line);

            match keys.get(&(line, occurrence)) {
                Some(&index) => {
                    self.seen[index].store(true, Ordering::Relaxed);
                    false
                }
                None => true,
            }
        });
    }

    /// The frozen findings this run did not produce, named as a person would look for them.
    ///
    /// These are the ones somebody has since fixed. Naming them is what stops a baseline from
    /// growing forever: a file that only ever gains lines stops describing the project. Only
    /// entries this run could have produced are named: those in one of the `checked` files, and
    /// those whose file no longer exists. An entry in a file the run never looked at says nothing
    /// about whether its finding is still there, and neither does a file whose existence cannot be
    /// determined.
    #[must_use]
    pub(crate) fn unmatched(&self, checked: &[Utf8PathBuf]) -> Vec<String> {
        let checked: HashSet<String> = checked.iter().map(|file| path::portable(&relative_to(&self.root, file))).collect();

        self.entries
            .iter()
            .zip(&self.seen)
            .filter(|(entry, seen)| {
                !seen.load(Ordering::Relaxed)
                    && (checked.contains(&entry.path) || self.root.join(&entry.path).try_exists().is_ok_and(|exists| !exists))
            })
            .map(|(entry, _seen)| format!("`{}` in {}", entry.word, entry.path))
            .collect()
    }

    /// How many findings are frozen.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is frozen.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// One word's occurrences in a source, counted by line fingerprint as far as the scan has gone.
struct Occurrences<'a> {
    source: &'a str,
    word: &'a str,
    matches: Peekable<MatchIndices<'a, &'a str>>,
    counted: HashMap<u32, u32>,
    reached: usize,
}

impl<'a> Occurrences<'a> {
    fn new(source: &'a str, word: &'a str) -> Self {
        Self {
            source,
            word,
            matches: source.match_indices(word).peekable(),
            counted: HashMap::new(),
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "A larger initial value only makes a first call at offset 0 reset the scan, and resetting a fresh scan rebuilds the identical fresh state before reached is set to the offset; every later call overwrites reached first.")]
            reached: 0,
        }
    }

    /// How many occurrences before `offset` sit on a line whose fingerprint is `line`.
    fn before(&mut self, offset: usize, line: u32) -> u32 {
        // #[gamma::skip(cond.always_true, relational.lt_to_le, tag = "performance-only", reason = "Resetting when the scan has not passed offset recounts every match before offset from the start of the source, producing the same per-fingerprint counts the incremental scan holds; only the amount of rescanning changes.")]
        if offset < self.reached {
            *self = Self::new(self.source, self.word);
        }
        self.reached = offset;

        while let Some(&(at, _word)) = self.matches.peek()
            && at < offset
        {
            let count = self.counted.entry(fingerprint(line_at(self.source, at))).or_default();
            *count = count.saturating_add(1);
            let _counted = self.matches.next();
        }

        self.counted.get(&line).copied().unwrap_or_default()
    }
}
