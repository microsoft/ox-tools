// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Byte spans and the arithmetic on them that must not underflow or wrap.

use cargo_spellotron_text::Span;

#[test]
fn len_and_emptiness_agree() {
    assert_eq!(Span::new(3, 7).len(), 4);
    assert!(!Span::new(3, 7).is_empty());
    assert_eq!(Span::new(5, 5).len(), 0);
    assert!(Span::new(5, 5).is_empty());
}

#[test]
fn an_inverted_span_is_empty_rather_than_underflowing() {
    let inverted = Span::new(9, 4);

    assert_eq!(inverted.len(), 0);
    assert!(inverted.is_empty());
}

#[test]
fn shifting_moves_both_ends() {
    assert_eq!(Span::new(3, 7).shifted(10), Span::new(13, 17));
}

#[test]
fn shifting_saturates_instead_of_wrapping() {
    assert_eq!(Span::new(1, 2).shifted(usize::MAX), Span::new(usize::MAX, usize::MAX));
}

#[test]
fn contains_excludes_the_end() {
    let span = Span::new(3, 5);

    assert!(!span.contains(2));
    assert!(span.contains(3));
    assert!(span.contains(4));
    assert!(!span.contains(5));
}
