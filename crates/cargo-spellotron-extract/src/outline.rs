// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use cargo_spellotron_text::Span;

use crate::Segment;

/// What checking a Markdown document's links needs from it, read exactly as [`extract`] reads it.
///
/// Link checking and spell checking must agree on which text is prose and which is markup, so
/// both take it from the one scan rather than each reading the document its own way.
///
/// [`extract`]: crate::extract
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MarkdownOutline {
    /// The prose, as `extract` finds it for a Markdown document.
    pub prose: Vec<Segment>,

    /// Where each line that opens a new block of prose starts, ascending. A reference label never
    /// continues from one block into the next.
    pub blocks: Vec<usize>,

    /// The inline links and link reference definitions, in the order they are written.
    pub links: Vec<MarkdownLink>,
}

/// An inline link or link reference definition in a Markdown document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownLink {
    /// A reference definition's label, or `None` for an inline link.
    pub label: Option<Span>,

    /// The destination, without the angle brackets that may surround it or any title after it.
    pub destination: Span,
}

impl MarkdownLink {
    /// This link with its spans moved `offset` bytes later.
    pub(crate) fn shifted(self, offset: usize) -> Self {
        Self {
            label: self.label.map(|label| label.shifted(offset)),
            destination: self.destination.shifted(offset),
        }
    }
}

/// Reads the prose, block starts, and links of a Markdown document.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::markdown_outline;
///
/// let source = "See [the guide](guide.md).\n";
/// let outline = markdown_outline(source);
///
/// assert_eq!(outline.links[0].destination.slice(source), Some("guide.md"));
/// ```
#[must_use]
pub fn markdown_outline(source: &str) -> MarkdownOutline {
    let mut outline = MarkdownOutline::default();
    crate::scanner::scan_markdown(source, &mut outline.prose, &mut outline.blocks, &mut outline.links);
    outline
}
