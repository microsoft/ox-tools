// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::Span;

/// A single word, and where it came from.
///
/// The lifetime ties the word to the text it was tokenized out of, so ordinary checking allocates
/// nothing per word. [`Word::span`] is always relative to whatever the tokenizer was told the base
/// offset was, which lets a word found inside an extracted comment still point at the right byte
/// of the original file.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_engine::{Span, Word};
///
/// let word = Word::new("HTTP2", Span::new(10, 15));
///
/// assert_eq!(word.text(), "HTTP2");
/// assert_eq!(word.span(), Span::new(10, 15));
/// assert!(word.is_all_caps());
/// assert!(word.has_digit());
/// assert_eq!(word.char_len(), 5);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Word<'a> {
    text: &'a str,
    span: Span,
}

impl<'a> Word<'a> {
    /// Creates a word covering `span`.
    ///
    /// See [`Word`] for a complete inspection example.
    #[must_use]
    pub const fn new(text: &'a str, span: Span) -> Self {
        Self { text, span }
    }

    /// The word itself.
    ///
    /// See [`Word`] for a complete inspection example.
    #[must_use]
    pub const fn text(&self) -> &'a str {
        self.text
    }

    /// Where the word sits.
    ///
    /// See [`Word`] for a complete inspection example.
    #[must_use]
    pub const fn span(&self) -> Span {
        self.span
    }

    /// Whether every cased character is uppercase, and there is at least one.
    ///
    /// This is the test for an acronym, which is the single largest source of noise in a code
    /// spell checker: `HTTP`, `UTF`, and `RFC` are not in any dictionary and never will be.
    ///
    /// See [`Word`] for an acronym example.
    #[must_use]
    pub fn is_all_caps(&self) -> bool {
        let mut saw_cased = false;

        for c in self.text.chars() {
            if c.is_lowercase() {
                return false;
            }

            saw_cased |= c.is_uppercase();
        }

        saw_cased
    }

    /// Whether the word contains a digit.
    ///
    /// See [`Word`] for a digit example.
    #[must_use]
    pub fn has_digit(&self) -> bool {
        self.text.chars().any(char::is_numeric)
    }

    /// The number of characters, which is what a length policy should be written against.
    ///
    /// Bytes would make the same policy mean different things in different languages, and a
    /// three-letter minimum that silently becomes a one-letter minimum for Japanese is the kind of
    /// surprise this project exists to avoid.
    ///
    /// See [`Word`] for a character-count example.
    #[must_use]
    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    /// [`Word::char_len`], [`Word::is_all_caps`], and [`Word::has_digit`] in one pass.
    pub(crate) fn shape(&self) -> Shape {
        let mut shape = Shape {
            char_len: 0,
            is_all_caps: false,
            has_digit: false,
        };
        let mut saw_lowercase = false;

        for c in self.text.chars() {
            shape.char_len += 1;
            saw_lowercase |= c.is_lowercase();
            shape.is_all_caps |= c.is_uppercase();
            shape.has_digit |= c.is_numeric();
        }

        shape.is_all_caps &= !saw_lowercase;
        shape
    }
}

/// The character-level properties a [`Policy`](crate::Policy) admits a word by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub(crate) char_len: usize,
    pub(crate) is_all_caps: bool,
    pub(crate) has_digit: bool,
}

#[cfg(test)]
mod tests {
    use super::{Shape, Word};
    use crate::Span;

    #[test]
    fn the_fused_shape_agrees_with_each_separate_predicate() {
        for text in [
            "", "a", "A", "HTTP", "HTTP2", "Http", "http2", "2", "__", "ǅ", "ǅA", "Ⅻ", "ⅻ", "ß", "SS", "ÉCOLE", "école", "١٢", "x١", "ﬀ",
            "日本", "Ω", "ω", "A-b",
        ] {
            let word = Word::new(text, Span::new(0, text.len()));
            assert_eq!(
                word.shape(),
                Shape {
                    char_len: word.char_len(),
                    is_all_caps: word.is_all_caps(),
                    has_digit: word.has_digit(),
                },
                "{text}"
            );
        }
    }
}
