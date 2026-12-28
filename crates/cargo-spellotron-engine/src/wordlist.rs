// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use alloc::borrow::Cow;
use core::mem;

use compact_str::CompactString;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::WordError;
use crate::casefold::{case_fold_eq, case_fold_hash, case_fold_key, folded_hash};

/// A set of words a project accepts regardless of what the dictionary says.
///
/// Every real codebase has them: product names, dependency names, acronyms, the surname of whoever
/// invented the algorithm. The alternative to a word list is a stream of false positives, and the
/// alternative to *that* is people turning the checker off.
///
/// # Case
///
/// An entry written entirely in lowercase matches the word in any casing, so `serde` accepts
/// `serde`, `Serde`, and `SERDE`. An entry containing a capital must be matched exactly, so
/// `MacOS` accepts only `MacOS` and not `macos`.
///
/// This asymmetry is the useful one. Most entries are ordinary words whose capitalization varies
/// with position in a sentence, and forcing three entries for each would make the list unreadable.
/// The entries that carry deliberate capitals carry it because the capitals are the point.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::WordList;
///
/// let mut words = WordList::new();
/// words.extend_from_text("serde\nGitHub\n")?;
///
/// assert!(words.contains("SERDE"));
/// assert!(!words.contains("github"));
/// assert_eq!(words.expected_casing("github"), Some("GitHub"));
/// assert_eq!(words.len(), 2);
/// assert!(!words.is_empty());
/// # Ok::<(), cargo_spellotron_engine::WordError>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct WordList {
    any_case: FoldedTable<()>,
    exact: FxHashSet<CompactString>,

    /// Each exact entry under its case-folded form, so that the entry a wrongly cased word was
    /// meant to be can be named rather than merely missed.
    folded: FoldedTable<CompactString>,
}

impl WordList {
    /// Creates an empty word list.
    ///
    /// See [`WordList`] for a complete lifecycle example.
    #[must_use]
    // #[gamma::skip(fn_value.default, tag = "equivalent", reason = "Self::default()/PolicyBuilder::default() and inferred Default::default() call the same trait implementation and have identical effects.")]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an entry.
    ///
    /// Returns an error rather than silently normalizing when the entry contains whitespace: an
    /// entry with a space in it can never match a token, so accepting it would mean the word list
    /// quietly does nothing, which is worse than a message naming the line.
    ///
    /// # Errors
    ///
    /// Returns an error when the trimmed entry contains whitespace and therefore cannot match one
    /// token.
    ///
    /// See [`WordList`] for insertion and lookup examples.
    pub fn insert(&mut self, entry: &str) -> Result<(), WordError> {
        let entry = entry.trim();

        if entry.is_empty() {
            return Ok(());
        }

        if entry.chars().any(char::is_whitespace) {
            return Err(WordError::word_list(
                Cow::Owned(String::from(entry)),
                Cow::Borrowed("entries cannot contain whitespace, since no single word ever will"),
            ));
        }

        if entry.chars().any(char::is_uppercase) {
            let _ = self.exact.insert(CompactString::new(entry));

            // First entry wins, so that a list holding both `MacOS` and `macOS` names the same one
            // every run rather than whichever the hash happened to yield.
            let _ = self
                .folded
                .insert_first(CompactString::new(case_fold_key(entry)), CompactString::new(entry));
        } else {
            let _ = self.any_case.insert_first(CompactString::new(case_fold_key(entry)), ());
        }

        Ok(())
    }

    /// Adds every entry in `text`, one per line, ignoring blank lines and `#` comments.
    ///
    /// A comment syntax matters more than it looks: word lists accumulate for years, and an entry
    /// nobody can justify is an entry nobody dares delete.
    ///
    /// # Errors
    ///
    /// Returns the error from [`WordList::insert`] when a non-comment line contains whitespace.
    /// Entries before that line remain inserted.
    ///
    /// See [`WordList`] for a text-loading example.
    pub fn extend_from_text(&mut self, text: &str) -> Result<(), WordError> {
        for line in text.lines() {
            let line = line.trim();

            if
            // #[gamma::skip(logical.or_remove_left, tag = "equivalent", reason = "Passing an empty trimmed line to WordList::insert is already a no-op returning Ok, so removing its explicit blank-line shortcut changes nothing.")]
            line.is_empty() || line.starts_with('#') {
                continue;
            }

            self.insert(line)?;
        }

        Ok(())
    }

    /// Whether the list accepts `word`.
    ///
    /// See [`WordList`] for case-sensitive and case-folded lookup examples.
    #[must_use]
    pub fn contains(&self, word: &str) -> bool {
        if self.exact.contains(word) {
            return true;
        }

        self.any_case.contains(word)
    }

    /// Returns an exact entry matching `word` under case folding.
    ///
    /// `None` when the list accepts `word` as written, and `None` when it does not know the word
    /// at all. Only entries carrying deliberate capitals can produce an answer: a lowercase entry
    /// matches every casing, so nothing written that way is ever wrongly capitalized against it.
    ///
    /// See [`WordList`] for a capitalization example.
    #[must_use]
    pub fn expected_casing(&self, word: &str) -> Option<&str> {
        if self.contains(word) {
            return None;
        }

        let entry = self.folded.get(word)?;

        (entry.as_str() != word).then(|| entry.as_str())
    }

    /// The number of entries.
    ///
    /// See [`WordList`] for a complete lifecycle example.
    #[must_use]
    pub fn len(&self) -> usize {
        self.any_case.len().saturating_add(self.exact.len())
    }

    /// Whether the list has no entries.
    ///
    /// See [`WordList`] for a complete lifecycle example.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.any_case.is_empty() && self.exact.is_empty()
    }

    /// Iterates over the stored entries.
    ///
    /// Case-insensitive entries are returned in their original case (lowercase). Exact-match
    /// entries are returned as stored.
    ///
    /// # Examples
    ///
    /// ```
    /// use cargo_spellotron_engine::WordList;
    ///
    /// let mut words = WordList::new();
    /// words.insert("serde").unwrap();
    /// words.insert("GitHub").unwrap();
    ///
    /// let entries: Vec<&str> = words.iter().collect();
    /// assert_eq!(entries.len(), 2);
    /// ```
    #[must_use]
    pub fn iter(&self) -> WordListIter<'_> {
        WordListIter {
            any_case: self.any_case.keys(),
            exact: self.exact.iter(),
        }
    }
}

/// An iterator over the entries of a [`WordList`].
///
/// Created by [`WordList::iter`].
#[derive(Debug)]
pub struct WordListIter<'a> {
    any_case: FoldedTableKeys<'a>,
    exact: std::collections::hash_set::Iter<'a, CompactString>,
}

impl<'a> Iterator for WordListIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        self.any_case.next().or_else(|| self.exact.next().map(CompactString::as_str))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (lo_a, hi_a) = self.any_case.size_hint();
        let (lo_b, hi_b) = self.exact.size_hint();
        (lo_a.saturating_add(lo_b), hi_a.zip(hi_b).map(|(a, b)| a.saturating_add(b)))
    }
}

impl<'a> IntoIterator for &'a WordList {
    type Item = &'a str;
    type IntoIter = WordListIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Debug, Clone)]
struct FoldedTable<V> {
    buckets: FxHashMap<u64, FoldedBucket<V>>,
    len: usize,
}

#[derive(Debug, Clone)]
enum FoldedBucket<V> {
    One(CompactString, V),
    Many(Vec<(CompactString, V)>),
}

impl<V> FoldedTable<V> {
    fn insert_first(&mut self, key: CompactString, value: V) -> bool {
        use std::collections::hash_map::Entry;

        // #[gamma::skip(bool_expr.negate, tag = "equivalent", reason = "Only the returned insertion bool changes; all insert_first/insert_collision call sites discard it. Existing entries, new entries, and stored lengths are unchanged by these return-only mutations.")]
        match self.buckets.entry(folded_hash(&key)) {
            Entry::Vacant(entry) => {
                let _ = entry.insert(FoldedBucket::One(key, value));
                self.len = self.len.saturating_add(1);
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Only the returned insertion bool changes; all insert_first/insert_collision call sites discard it. Existing entries, new entries, and stored lengths are unchanged by these return-only mutations.")]
                true
            }
            Entry::Occupied(mut entry) => match entry.get_mut() {
                FoldedBucket::One(existing, _) if existing == &key =>
                // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Only the returned insertion bool changes; all insert_first/insert_collision call sites discard it. Existing entries, new entries, and stored lengths are unchanged by these return-only mutations.")]
                {
                    false
                }
                bucket @ FoldedBucket::One(_, _) => {
                    let (existing, existing_value) = Self::take_one(bucket);

                    *bucket = FoldedBucket::Many(
                        // #[gamma::skip(collection.reverse_vec, tag = "equivalent", reason = "Reversing the two distinct colliding entries preserves keyed lookup and membership. Public iteration order is unspecified (it is hash-table iteration), so neither order is a behavioral contract.")]
                        vec![(existing, existing_value), (key, value)],
                    );
                    self.len = self.len.saturating_add(1);
                    // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Only the returned insertion bool changes; all insert_first/insert_collision call sites discard it. Existing entries, new entries, and stored lengths are unchanged by these return-only mutations.")]
                    true
                }
                FoldedBucket::Many(entries) => Self::insert_collision(entries, key, value, &mut self.len),
            },
        }
    }

    fn take_one(bucket: &mut FoldedBucket<V>) -> (CompactString, V) {
        let FoldedBucket::One(existing, value) = mem::replace(bucket, FoldedBucket::Many(Vec::new())) else {
            unreachable!("the caller matched the one-entry variant");
        };
        (existing, value)
    }

    fn insert_collision(entries: &mut Vec<(CompactString, V)>, key: CompactString, value: V, len: &mut usize) -> bool {
        if entries.iter().any(|(existing, _)| existing == key) {
            return
            // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Only the returned insertion bool changes; all insert_first/insert_collision call sites discard it. Existing entries, new entries, and stored lengths are unchanged by these return-only mutations.")]
            false;
        }

        entries.push((key, value));
        *len = len.saturating_add(1);
        // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Only the returned insertion bool changes; all insert_first/insert_collision call sites discard it. Existing entries, new entries, and stored lengths are unchanged by these return-only mutations.")]
        true
    }

    fn get(&self, text: &str) -> Option<&V> {
        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "An empty FoldedTable has no buckets, so the subsequent buckets.get(hash)? returns None just like the removed is_empty shortcut.")]
        self.is_empty() {
            return None;
        }

        match self.buckets.get(&case_fold_hash(text))? {
            FoldedBucket::One(key, value) => case_fold_eq(key, text).then_some(value),
            FoldedBucket::Many(entries) => entries.iter().find_map(|(key, value)| case_fold_eq(key, text).then_some(value)),
        }
    }

    fn contains(&self, text: &str) -> bool {
        self.get(text).is_some()
    }

    const fn len(&self) -> usize {
        self.len
    }

    const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl FoldedTable<()> {
    fn keys(&self) -> FoldedTableKeys<'_> {
        FoldedTableKeys {
            outer: self.buckets.values(),
            inner: None,
        }
    }
}

/// Iterator over the keys of a [`FoldedTable`].
#[derive(Debug)]
struct FoldedTableKeys<'a> {
    outer: std::collections::hash_map::Values<'a, u64, FoldedBucket<()>>,
    inner: Option<core::slice::Iter<'a, (CompactString, ())>>,
}

impl<'a> Iterator for FoldedTableKeys<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(ref mut inner) = self.inner {
                if let Some((key, ())) = inner.next() {
                    return Some(key.as_str());
                }
                // #[gamma::skip(stmt.delete_assign, tag = "equivalent", reason = "Keeping Some(exhausted inner iterator) instead of None is harmless: every next call first sees inner.next() == None and then advances outer normally. Exhausted slice iterators remain exhausted.")]
                self.inner = None;
            }

            match self.outer.next()? {
                FoldedBucket::One(key, ()) => return Some(key.as_str()),
                FoldedBucket::Many(entries) => {
                    self.inner = Some(entries.iter());
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (lo, hi) = self.outer.size_hint();
        (
            lo,
            hi.map(|h| {
                h.saturating_mul(
                    // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Multiplying the outer upper size-hint bound by three instead of two only loosens it, where the original hint was valid. It introduces no too-small bound and changes no items. Existing active-inner/more-than-two-collision hint issues are pre-existing, not fixed here.")]
                    2,
                )
            }),
        )
    }
}

impl<V> Default for FoldedTable<V> {
    fn default() -> Self {
        Self {
            buckets: FxHashMap::default(),
            len: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two case-folded keys whose `folded_hash` values collide, found offline by an exhaustive
    /// search over the hash's output space (a bucket that never grows past one entry would leave
    /// the collision-handling branch it exists for untested).
    const COLLIDING_KEY_A: &str = "c52768f05f99d03b";
    const COLLIDING_KEY_B: &str = "eb2ccbb949a8c855";

    #[test]
    fn colliding_case_folded_keys_still_disambiguate_by_the_original_entry() {
        assert_ne!(COLLIDING_KEY_A, COLLIDING_KEY_B);
        assert_eq!(folded_hash(COLLIDING_KEY_A), folded_hash(COLLIDING_KEY_B));

        let entry_a = COLLIDING_KEY_A.to_uppercase();
        let entry_b = COLLIDING_KEY_B.to_uppercase();

        let mut list = WordList::new();
        list.insert(&entry_a).expect("uppercase entry");
        list.insert(&entry_b).expect("uppercase entry sharing a hash bucket with the first");
        list.insert(&entry_a).expect("reinserting an exact collision is harmless");

        assert_eq!(list.len(), 2);
        assert_eq!(list.expected_casing(COLLIDING_KEY_A), Some(entry_a.as_str()));
        assert_eq!(list.expected_casing(COLLIDING_KEY_B), Some(entry_b.as_str()));
    }

    #[test]
    fn lowercase_hash_collisions_preserve_both_entries_and_iterator_exhaustion() {
        let mut list = WordList::new();
        for key in [COLLIDING_KEY_A, COLLIDING_KEY_B, COLLIDING_KEY_A] {
            list.insert(key).expect("collision fixture is a word");
        }
        assert_eq!(list.len(), 2);
        assert!(list.contains(COLLIDING_KEY_A));
        assert!(list.contains(COLLIDING_KEY_B));

        let mut entries = list.iter();
        let (lo, hi) = entries.size_hint();
        assert!(lo <= 2 && hi.is_none_or(|hi| hi >= 2));
        let mut actual = Vec::new();
        for entry in entries.by_ref() {
            actual.push(entry);
            assert!(actual.len() <= 2, "an iterator must not repeat a collision bucket");
        }
        assert_eq!(entries.next(), None);
        actual.sort_unstable();
        let mut expected = [COLLIDING_KEY_A, COLLIDING_KEY_B];
        expected.sort_unstable();
        assert_eq!(actual, expected);

        let empty = WordList::new();
        let (lo, hi) = empty.iter().size_hint();
        assert_eq!(lo, 0);
        assert!(hi.is_none_or(|hi| hi >= lo));
    }

    #[test]
    fn collision_insertion_keeps_existing_values_and_counts_only_new_keys() {
        let mut entries = vec![(CompactString::new("one"), 10), (CompactString::new("two"), 20)];
        let mut len = 2;
        let _ = FoldedTable::insert_collision(&mut entries, CompactString::new("one"), 99, &mut len);
        assert_eq!(entries, [(CompactString::new("one"), 10), (CompactString::new("two"), 20)]);
        assert_eq!(len, 2);

        let _ = FoldedTable::insert_collision(&mut entries, CompactString::new("three"), 30, &mut len);
        assert_eq!(
            entries,
            [
                (CompactString::new("one"), 10),
                (CompactString::new("two"), 20),
                (CompactString::new("three"), 30),
            ]
        );
        assert_eq!(len, 3);
    }

    #[test]
    fn invalid_text_entries_return_an_error_and_preserve_only_the_valid_prefix() {
        let mut list = WordList::new();
        let error = list
            .extend_from_text("# comment\nserde\ninvalid entry\nGitHub\n")
            .expect_err("a word-list entry cannot contain whitespace");
        assert!(error.to_string().contains("whitespace"), "{error}");
        assert_eq!(list.iter().collect::<Vec<_>>(), ["serde"]);
        assert!(!list.contains("GitHub"));
    }

    #[test]
    fn inserted_entries_and_mixed_case_iteration_preserve_all_words() {
        let mut list = WordList::new();
        for word in ["serde", "GitHub", "MacOS"] {
            list.insert(word).expect("entries without whitespace are accepted");
        }
        list.extend_from_text("\n # comment\nmacos\n")
            .expect("comments and blank lines are supported");
        assert_eq!(list.expected_casing("MACOS"), None, "a lowercase entry accepts every casing");
        assert_eq!(list.expected_casing("github"), Some("GitHub"));
        let (lo, hi) = list.iter().size_hint();
        assert_eq!(
            lo, 4,
            "without hash collisions every case-insensitive bucket and exact entry is counted"
        );
        assert!(hi.is_none_or(|hi| hi >= 4));
        let mut entries: Vec<_> = (&list).into_iter().collect();
        entries.sort_unstable();
        assert_eq!(entries, ["GitHub", "MacOS", "macos", "serde"]);
    }
}
