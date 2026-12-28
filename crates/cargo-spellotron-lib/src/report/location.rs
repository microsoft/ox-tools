// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::ops::Range;
use std::sync::OnceLock;

/// Where a byte offset falls in a file, using unified-diff line boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    /// The line, counted from one.
    pub line: usize,

    /// The column, counted from one in characters rather than bytes.
    pub column: usize,
}

/// The line boundaries of a file, so that offsets can be turned into positions.
///
/// Built once per file rather than per finding: locating an offset by scanning from the start of
/// the file is fine for one misspelling and quadratic for a thousand, and a file with a thousand
/// misspellings is exactly the case someone is running the tool to fix. The lines are found on
/// first use, so a file nobody asks about, such as one without findings, is never scanned.
#[derive(Debug)]
pub struct LineIndex<'a> {
    source: &'a str,

    /// The byte offset at which each line starts. Always begins with zero once computed.
    starts: OnceLock<Vec<usize>>,
}

impl<'a> LineIndex<'a> {
    /// Indexes the lines of `source`, with line feed as the sole line boundary.
    ///
    /// This is Git's unified-diff model: CRLF ends a line at its LF, while a bare carriage return
    /// is content. Reports and diff filtering therefore use the same coordinates.
    #[must_use]
    pub const fn new(source: &'a str) -> Self {
        Self {
            source,
            starts: OnceLock::new(),
        }
    }

    fn starts(&self) -> &[usize] {
        self.starts.get_or_init(|| {
            let mut starts = vec![0];
            starts.extend(memchr::memchr_iter(b'\n', self.source.as_bytes()).map(|offset| offset + 1));
            starts
        })
    }

    /// The number of lines, counting a trailing newline as ending a line rather than starting one.
    #[must_use]
    pub fn line_count(&self) -> usize {
        let starts = self.starts();
        if self.source.ends_with('\n') {
            starts.len() - 1
        } else {
            starts.len()
        }
    }

    /// Where `offset` falls.
    ///
    /// An offset past the end of the file is reported at the end of the file rather than refused,
    /// because a caller in that position has nothing better to do with the failure and a position
    /// that is merely approximate is more useful than none.
    #[must_use]
    pub fn locate(&self, offset: usize) -> Location {
        let offset = offset.min(self.source.len());
        let starts = self.starts();
        let index = starts.partition_point(|start| *start <= offset).saturating_sub(1);
        let start = starts.get(index).copied().unwrap_or(
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "LineIndex starts always contains zero; its clamped partition index is saturating_sub(1) of a count bounded by starts.len(), so starts.get(index) is always Some.")]
            0,
        );

        let column = self.source.get(start..offset).map_or(1, |text| text.chars().count() + 1);

        Location { line: index + 1, column }
    }

    /// The text of `line`, counted from one, without its line ending.
    #[must_use]
    pub fn line_text(&self, line: usize) -> Option<&'a str> {
        let starts = self.starts();
        let start = *starts.get(line.checked_sub(1)?)?;
        let end = starts.get(line).map_or(self.source.len(), |next| *next);

        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "Line starts are zero or directly follow an ASCII line feed, increase strictly and never exceed the source length, and end is the next start or that length, so the range is always a valid char-boundary slice.")]
        let text = self.source.get(start..end)?;
        Some(text.strip_suffix('\n').map_or(text, |line| line.strip_suffix('\r').unwrap_or(line)))
    }

    /// The byte range of `line` within the file, without its line ending.
    #[must_use]
    pub fn line_range(&self, line: usize) -> Option<Range<usize>> {
        let start = *self.starts().get(line.checked_sub(1)?)?;
        // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "line_text repeats the start lookup that just succeeded and then slices a valid line range, so it always returns Some here.")]
        let text = self.line_text(line)?;

        Some(start..start + text.len())
    }
}

#[cfg(test)]
mod tests {
    use super::{LineIndex, Location};

    #[test]
    fn regression_locations_count_unicode_characters_and_handle_partial_codepoints() {
        let source = "café\r\n界x\n";
        let index = LineIndex::new(source);
        for (offset, line, column) in [(0, 1, 1), (3, 1, 4), (4, 1, 1), (5, 1, 5), (7, 2, 1), (10, 2, 2), (999, 3, 1)] {
            assert_eq!(index.locate(offset), Location { line, column }, "offset {offset}");
        }
        assert_eq!(index.line_text(1), Some("café"));
        assert_eq!(index.line_range(2), Some(7..11));
        assert_eq!(index.line_range(0), None);
        assert_eq!(index.line_range(4), None);
    }

    #[test]
    fn lines_are_found_only_when_first_asked_for() {
        let index = LineIndex::new("one\ntwo\n");
        assert!(index.starts.get().is_none(), "constructing an index scans nothing");

        assert_eq!(index.line_count(), 2);
        assert_eq!(index.starts.get().map(Vec::as_slice), Some([0, 4, 8].as_slice()));
    }
}
