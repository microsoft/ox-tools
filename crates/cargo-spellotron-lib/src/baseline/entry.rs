// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::borrow::Cow;

use camino::Utf8Path;

use crate::path;
use crate::profile::relative_to;

/// One frozen finding.
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Entry {
    /// The file, relative to the project root, written with forward slashes.
    pub(super) path: String,

    /// The word that was reported.
    pub(super) word: String,

    /// A fingerprint of the line it was on.
    pub(super) fingerprint: u32,

    /// Which occurrence of the same word on identical line text this is.
    pub(super) occurrence: u32,
}

impl Entry {
    /// The entry one finding would be frozen as.
    pub(super) fn of(root: &Utf8Path, path: &Utf8Path, source: &str, word: &str, offset: usize) -> Self {
        let line_fingerprint = fingerprint(line_at(source, offset));

        Self {
            path: normalize(&relative_to(root, path)),
            word: word.to_owned(),
            fingerprint: line_fingerprint,
            occurrence: occurrence(source, word, line_fingerprint, offset),
        }
    }

    /// Reads one line of a baseline file.
    ///
    /// Split from the right, because a path may contain a space and neither a word nor a
    /// fingerprint ever will.
    pub(super) fn parse(line: &str) -> Option<Self> {
        let (rest, last) = line.rsplit_once(char::is_whitespace)?;
        let (rest, fingerprint, occurrence) = if let Some(number) = last.strip_prefix('#') {
            let (rest, fingerprint) = rest.trim_end().rsplit_once(char::is_whitespace)?;

            (rest, fingerprint, number.parse().ok()?)
        } else {
            (rest, last, 0)
        };
        let (path, word) = rest.trim_end().rsplit_once(char::is_whitespace)?;

        let path = path.trim();
        let word = word.trim();

        // The word cannot be empty: the split found whitespace after `trim_end`, so there is at
        // least one character to its right. The path can, when the line begins with whitespace.
        if path.is_empty() {
            return None;
        }

        Some(Self {
            path: unquote(path),
            word: word.to_owned(),
            fingerprint: u32::from_str_radix(fingerprint.trim(), 16).ok()?,
            occurrence,
        })
    }

    /// The path as an entry line writes it.
    ///
    /// Written as is when reading the line back yields it again. A path that would be read as a
    /// comment, would lose leading or trailing whitespace, or would break the line is written as a
    /// JSON string instead; so is one that starts with a quote, so that it is not taken for one.
    pub(super) fn written_path(&self) -> Cow<'_, str> {
        let path = self.path.as_str();
        // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "A char-array pattern matches when the first character equals any element, so the element order cannot change the result.")]
        let plain = !path.starts_with(['#', '"']) && path.trim() == path && !path.contains(char::is_control);

        if plain {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(serde_json::to_string(path).expect("serializing a string into memory cannot fail"))
        }
    }
}

/// The path an entry line names: a quoted path decoded, any other read as written.
///
/// A quoted path that does not decode is read as written, so a baseline from before quoting
/// existed still names the file it did.
fn unquote(path: &str) -> String {
    // #[gamma::skip(string.starts_with_to_ends_with, tag = "equivalent", reason = "Parse passes a trimmed path, and serde_json decodes a String only from text that both starts and ends with a quote, its only permitted trailing whitespace being ASCII whitespace that trim already removed. Either guard therefore selects the decoded branch for exactly the same paths.")]
    if path.starts_with('"')
        && let Ok(decoded) = serde_json::from_str::<String>(path)
    {
        return decoded;
    }

    path.to_owned()
}

fn occurrence(source: &str, word: &str, line_fingerprint: u32, offset: usize) -> u32 {
    source
        .match_indices(word)
        .take_while(|(at, _word)| *at < offset)
        .filter(|(at, _word)| fingerprint(line_at(source, *at)) == line_fingerprint)
        .count()
        .try_into()
        .unwrap_or(
            // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "The count exceeds u32::MAX only with more than four billion matches, which needs a source far larger than the MAX_FILE_BYTES checking limit; the fallback is never selected.")]
            u32::MAX,
        )
}

/// A path as a baseline writes it: with forward slashes.
///
/// The file is committed and read on every platform the project is developed on, so a separator
/// that differed between them would make the baseline resurrect every finding for half the team.
fn normalize(path: &Utf8Path) -> String {
    path::portable(path)
}

/// The line of `source` that `offset` falls on, trimmed.
pub(super) fn line_at(source: &str, offset: usize) -> &str {
    let offset = offset.min(source.len());

    // Both ends are found at a line break, which is a character boundary, so neither of these can
    // split a character — and the `get` covers the case where `offset` landed inside one.
    let start = source.get(..offset).and_then(|before| before.rfind('\n')).map_or(0, |index|
        // #[gamma::skip(arith.add_to_mul, tag = "equivalent", reason = "The changed start includes exactly the preceding newline rather than starting immediately after it; line_at trims the resulting slice, removing that newline and all leading whitespace in either case. Returned text and baseline fingerprint are identical.")]
        index +
        // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "The changed start includes exactly the preceding newline rather than starting immediately after it; line_at trims the resulting slice, removing that newline and all leading whitespace in either case. Returned text and baseline fingerprint are identical.")]
        1);
    let end = source
        .get(offset..)
        .and_then(|after| after.find('\n'))
        .map_or(source.len(), |index| offset + index);

    source.get(start..end).unwrap_or_default().trim()
}

/// A stable fingerprint of one line.
///
/// FNV-1a, written out rather than taken from a hasher, because this value is committed to other
/// people's repositories: it has to mean the same thing next year, on another platform, built with
/// another compiler. A `Hash` implementation guarantees none of that.
pub(super) fn fingerprint(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;

    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }

    hash
}
