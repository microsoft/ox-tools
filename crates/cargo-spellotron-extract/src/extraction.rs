// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{Language, Segment};

/// Finds every run of checkable text in `source`, in the order it appears.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::{Language, SegmentKind, extract};
///
/// let source = "// hello";
/// let segments = extract(Language::Rust, source);
///
/// assert_eq!(segments[0].kind(), SegmentKind::Comment);
/// assert_eq!(segments[0].text(source), Some("hello"));
/// ```
#[must_use]
pub fn extract(language: Language, source: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    extract_into(language, source, &mut segments);
    segments
}

/// Finds every run of checkable text in `source`, appending to an existing buffer.
///
/// Checking a tree means doing this once per file, and the buffer is what keeps that from being
/// one allocation per file plus one per segment.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_extract::{Language, extract_into};
///
/// let mut segments = Vec::new();
/// extract_into(Language::Rust, "// first", &mut segments);
/// extract_into(Language::Markdown, "second", &mut segments);
///
/// assert_eq!(segments.len(), 2);
/// ```
pub fn extract_into(language: Language, source: &str, out: &mut Vec<Segment>) {
    crate::scanner::scan(language.syntax(), source, out);
}
