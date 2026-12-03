// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use lsp_types::Position;

/// A document's line boundaries, for converting between byte offsets and protocol positions.
///
/// The protocol counts columns in UTF-16 code units, and this tool counts in bytes. The conversion
/// is the single most common source of off-by-one bugs in a language server, and the only way for
/// it not to be one here is for it to live in one place with tests of its own.
///
/// # Example
///
/// ```
/// use cargo_spellotron_lsp::TextIndex;
/// use lsp_types::Position;
///
/// let text = "// 😀 word\n";
/// let index = TextIndex::new(text);
/// let word = text.find("word").expect("the word is present");
///
/// assert_eq!(
///     index.position(word),
///     Position {
///         line: 0,
///         character: 6
///     }
/// );
/// assert_eq!(
///     index.offset(Position {
///         line: 0,
///         character: 6
///     }),
///     word
/// );
/// ```
#[derive(Debug)]
pub struct TextIndex<'a> {
    text: &'a str,

    /// The byte offset at which each line starts. Always begins with zero.
    starts: Vec<usize>,

    /// Character boundaries at most about [`CHECKPOINT_SPACING`] bytes apart, each with the UTF-16
    /// units before it. Always begins with `(0, 0)`.
    ///
    /// They bound the text a position has to count to the gap after one checkpoint, so converting
    /// every finding of a long line does not count that line again for each.
    checkpoints: Vec<(usize, usize)>,
}

/// How many bytes apart [`TextIndex`] records UTF-16 checkpoints.
const CHECKPOINT_SPACING: usize = 1024;

impl<'a> TextIndex<'a> {
    /// Indexes `text`.
    ///
    /// See the [`TextIndex` example](TextIndex#example).
    #[must_use]
    pub fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        let bytes = text.as_bytes();
        let mut offset = 0;

        while offset < bytes.len() {
            match bytes[offset] {
                b'\r' if bytes.get(offset + 1) == Some(&b'\n') => {
                    starts.push(offset + 2);
                    // #[gamma::skip(assign.add_to_sub, tag = "outofmem", reason = "These mutations exceeded the memory limit in the 2026-11-27 campaign.")]
                    offset += 1;
                }
                b'\r' | b'\n' => starts.push(offset + 1),
                _ => {}
            }

            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            offset +=
            // #[gamma::skip(literal.int_decrement, tag = "timeout", reason = "These mutations timed out in the 2026-11-27 campaign.")]
            1;
        }

        let mut checkpoints = vec![(0, 0)];
        let mut units = 0;
        let mut last = 0;

        for (offset, character) in text.char_indices() {
            if offset - last >= CHECKPOINT_SPACING {
                checkpoints.push((offset, units));
                last = offset;
            }

            units += character.len_utf16();
        }

        Self { text, starts, checkpoints }
    }

    /// The nearest checkpoint at or before `offset`.
    fn checkpoint_before(&self, offset: usize) -> (usize, usize) {
        let index = self.checkpoints.partition_point(|(at, _)| *at <= offset).saturating_sub(1);

        // #[gamma::skip(fallback.unwrap_or_to_default, literal.int_increment, tag = "equivalent", reason = "checkpoints is initialized with (0, 0) and is never emptied, so partition_point returns at most checkpoints.len() and saturating_sub(1) always yields an existing index; the fallback never executes, and (0, 0) is also the tuple's default.")]
        self.checkpoints.get(index).copied().unwrap_or((0, 0))
    }

    /// The UTF-16 units before `offset`, a character boundary.
    fn units_before(&self, offset: usize) -> usize {
        let (at, units) = self.checkpoint_before(offset);

        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Only the map_or fallback literal is an integer here. at is a checkpoint's character boundary no greater than offset, and every caller passes a character boundary within the text, so the slice always exists and the fallback never executes.")]
        units
            + self
                .text
                .get(at..offset)
                .map_or(0, |gap| gap.chars().map(char::len_utf16).sum::<usize>())
    }

    /// The protocol position of a byte offset.
    ///
    /// See the [`TextIndex` example](TextIndex#example).
    #[must_use]
    pub fn position(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let index = self.starts.partition_point(|start| *start <= offset).saturating_sub(1);
        let start = self.starts.get(index).copied().unwrap_or(
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "TextIndex::starts is initialized with zero and is never emptied. partition_point returns at most starts.len(); saturating_sub(1) therefore always yields an existing index. The get(index).unwrap_or fallback cannot execute for any TextIndex constructible through its public API.")]
            0,
        );

        let character = if self.text.is_char_boundary(offset) {
            self.units_before(offset) - self.units_before(start)
        } else {
            0
        };

        Position {
            line: u32::try_from(index).unwrap_or(
                // #[gamma::skip(expr.decrement, tag = "resource-boundary", reason = "Only the error fallback of u32::try_from(index) changes. It requires more than 4,294,967,295 line boundaries (the starts vector alone exceeds 32 GiB on native 64-bit); no bounded deterministic fixture can reach this branch.")]
                u32::MAX,
            ),
            character: u32::try_from(character).unwrap_or(
                // #[gamma::skip(expr.decrement, tag = "resource-boundary", reason = "Only the error fallback of u32::try_from(character) changes. It requires more than 4,294,967,295 UTF-16 units on one line, hence a multi-GiB in-memory string, outside bounded in-process test resources.")]
                u32::MAX,
            ),
        }
    }

    /// The byte offset of a protocol position.
    ///
    /// A position past the end of a line, or past the end of the document, is clamped rather than
    /// refused. Editors do send such positions — a selection that ends at the end of a line is the
    /// usual case — and a server that treats them as errors is a server that stops responding.
    ///
    /// See the [`TextIndex` example](TextIndex#example).
    #[must_use]
    pub fn offset(&self, position: Position) -> usize {
        let line = position.line as usize;
        let Some(start) = self.starts.get(line).copied() else {
            return self.text.len();
        };

        // Both ends come from `starts`, which holds ascending character boundaries within the same
        // text, so the slice is always there; were it not, an empty line clamps to `end`, which is
        // the same sort of answer this function gives for a position past the end of the document.
        let end = self.starts.get(line + 1).map_or(self.text.len(), |next| {
            let bytes = self.text.as_bytes();
            let before_break = next.saturating_sub(1);

            if bytes.get(before_break) == Some(&b'\n') && bytes.get(before_break.saturating_sub(1)) == Some(&b'\r') {
                before_break.saturating_sub(1)
            } else {
                debug_assert!(
                    matches!(bytes.get(before_break), Some(b'\r' | b'\n')),
                    "line start {next} does not follow a line break; the byte before it is {:?}",
                    bytes.get(before_break)
                );
                before_break
            }
        });
        let text = self.text.get(start..end).unwrap_or_default();

        let mut remaining = position.character as usize;

        for (offset, character) in text.char_indices() {
            if remaining == 0 {
                return start + offset;
            }

            remaining = remaining.saturating_sub(character.len_utf16());
        }

        end
    }
}

#[cfg(test)]
mod tests {
    use lsp_types::Position;

    use super::{CHECKPOINT_SPACING, TextIndex};

    /// A long single line, then short lines, mixing one-, two-, three-, and four-byte characters
    /// so that checkpoints land beside every width.
    fn sample() -> String {
        let mut text = "aé€😀".repeat(2_000);
        text.push_str("\r\nshort 😀 line\nlast é");
        text
    }

    #[test]
    fn a_position_counts_only_the_gap_after_the_nearest_checkpoint() {
        let text = sample();
        let index = TextIndex::new(&text);

        for (offset, _) in text.char_indices() {
            let (at, _) = index.checkpoint_before(offset);
            assert!(at <= offset && offset - at < CHECKPOINT_SPACING + 4, "{offset} counts from {at}");
        }
    }

    #[test]
    fn checkpoints_are_one_spacing_apart_and_each_counts_from_itself() {
        let text = "é".repeat(CHECKPOINT_SPACING * 3 / 2);
        let index = TextIndex::new(&text);

        assert_eq!(
            index.checkpoints,
            [
                (0, 0),
                (CHECKPOINT_SPACING, CHECKPOINT_SPACING / 2),
                (2 * CHECKPOINT_SPACING, CHECKPOINT_SPACING)
            ]
        );
        for &(at, units) in &index.checkpoints {
            assert_eq!(index.checkpoint_before(at), (at, units));
            assert_eq!(index.units_before(at), units);
        }
        assert_eq!(index.units_before(text.len()), CHECKPOINT_SPACING * 3 / 2);
    }

    #[test]
    fn checkpointed_positions_match_counting_from_the_line_start() {
        let text = sample();
        let index = TextIndex::new(&text);

        for (offset, _) in text.char_indices().step_by(5).chain([(text.len(), ' ')]) {
            let line_start = text
                .get(..offset)
                .and_then(|before| before.rfind('\n'))
                .map_or(0, |newline| newline + 1);
            let line = text.get(..line_start).map_or(0, |before| before.matches('\n').count());
            let character = text.get(line_start..offset).map_or(0, |prefix| prefix.encode_utf16().count());

            assert_eq!(
                index.position(offset),
                Position {
                    line: u32::try_from(line).expect("the sample has few lines"),
                    character: u32::try_from(character).expect("the sample's lines are short"),
                },
                "offset {offset}"
            );
        }
    }
}
