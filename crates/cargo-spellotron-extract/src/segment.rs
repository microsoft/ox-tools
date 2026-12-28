// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{self, Display, Formatter};

use cargo_spellotron_text::Span;

/// What a run of extracted text is.
///
/// The distinction exists because the answer to "should this be spell checked?" differs by kind
/// and by project. Comments are always worth checking. String literals are worth checking in a
/// user interface and pure noise in a test fixture. Documentation comments are the text most likely
/// to be read by someone who is not on the team, and so the text where a typo costs the most.
/// Identifiers are the names the project chose, where a typo outlives every review it passes. A
/// file's name is none of those things and is not found by scanning a file at all, but a caller
/// that checks one needs a kind to report it under, so it is named here too.
///
/// The variants share the stable naming behavior demonstrated here.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::SegmentKind;
///
/// assert_eq!(SegmentKind::DocComment.name(), "doc-comment");
/// assert_eq!(SegmentKind::FileName.to_string(), "filename");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SegmentKind {
    /// An ordinary comment.
    Comment,

    /// A documentation comment: `///` and `//!` in Rust, `/** */` in Java, `"""` in Python.
    DocComment,

    /// The contents of a string literal.
    StringLiteral,

    /// Text in a file that is prose throughout, such as Markdown or a plain text file.
    Prose,

    /// The name a declaration introduces: the `read` of `fn read()`, the `Config` of `class
    /// Config`.
    ///
    /// Only declarations, never uses. A name imported from a dependency is not one the reader can
    /// correct, so reporting it is noise; the name a file declares is one the project chose and
    /// one it will keep copying, because the next person to need it copies the spelling rather
    /// than fixing it.
    Identifier,

    /// The name of a file, rather than anything inside one.
    ///
    /// No extractor produces this: a file's name is not text found in a file, and the scanner is
    /// given a file's contents. It exists so that a caller checking the names of the files it
    /// walks has an honest kind to report a finding under, instead of filing it as prose and
    /// leaving a reader to work out why a Markdown document was blamed for its own title.
    FileName,
}

impl SegmentKind {
    /// A stable lowercase name, as used in configuration and in `--include`/`--exclude` selectors.
    ///
    /// See the [`SegmentKind`] example for naming and display.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::DocComment => "doc-comment",
            Self::StringLiteral => "string",
            Self::Prose => "prose",
            Self::Identifier => "identifier",
            Self::FileName => "filename",
        }
    }
}

impl Display for SegmentKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A run of checkable text found in a source file.
///
/// The span covers the text only, never the syntax that delimited it: a `//` comment's span starts
/// after the slashes, and a string literal's span starts after the quote. A caller can therefore
/// hand the span straight to a checker, and a fix can splice a replacement into the file without
/// having to know what language it came from.
///
/// The derived ordering compares `kind` first and then `span`, which means segments sort by
/// category and then by position — the order a report would present them in.
///
/// # Examples
///
/// ```
/// use std::collections::HashSet;
///
/// use cargo_spellotron_extract::{Segment, SegmentKind};
/// use cargo_spellotron_text::Span;
///
/// let source = "// hello";
/// let segment = Segment::new(SegmentKind::Comment, Span::new(3, 8));
///
/// assert_eq!(segment.kind(), SegmentKind::Comment);
/// assert_eq!(segment.span(), Span::new(3, 8));
/// assert_eq!(segment.text(source), Some("hello"));
///
/// // Segments can be sorted and collected into hash-based containers.
/// let mut segments = vec![
///     Segment::new(SegmentKind::DocComment, Span::new(0, 5)),
///     Segment::new(SegmentKind::Comment, Span::new(10, 15)),
/// ];
/// segments.sort();
/// assert_eq!(segments[0].kind(), SegmentKind::Comment);
///
/// let set: HashSet<Segment> = segments.into_iter().collect();
/// assert_eq!(set.len(), 2);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Segment {
    kind: SegmentKind,
    span: Span,
}

impl Segment {
    /// Records a segment of `kind` covering `span`.
    ///
    /// See the [`Segment`] example for construction and access.
    #[must_use]
    pub const fn new(kind: SegmentKind, span: Span) -> Self {
        Self { kind, span }
    }

    /// What this segment is.
    ///
    /// See the [`Segment`] example for construction and access.
    #[must_use]
    pub const fn kind(&self) -> SegmentKind {
        self.kind
    }

    /// Where the text sits in the file.
    ///
    /// See the [`Segment`] example for construction and access.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// The text itself, given the source it was extracted from.
    ///
    /// Returns `None` when `source` is not the file the segment came from, which is the only way
    /// the span can fail to land on character boundaries.
    ///
    /// See the [`Segment`] example for slicing the original source.
    #[must_use]
    pub fn text<'a>(&self, source: &'a str) -> Option<&'a str> {
        self.span.slice(source)
    }
}
