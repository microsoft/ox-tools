// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Tokenization must terminate, report spans that slice to the words they name, and find the words
//! a text plainly contains.

use core::time::Duration;

use bolero::check;
use cargo_spellotron_engine::{Span, Tokenizer, Word};

/// Separators that never join two letter runs into one word.
const SEPARATORS: &[char] = &[
    ' ', '\t', '\n', '\r', '\u{b}', '\u{c}', '\u{a0}', '\u{2028}', ',', ';', '!', '?', '(', ')', '"', '-',
];

fn main() {
    check!().with_test_time(Duration::MAX).with_iterations(0).for_each(|data: &[u8]| {
        let Ok(source) = str::from_utf8(data) else {
            return;
        };
        let letter_runs = letter_runs(data);

        for tokenizer in [
            Tokenizer::new(),
            Tokenizer::new().with_split_identifiers(false),
            Tokenizer::new().with_skip_code_spans(false),
            Tokenizer::new().with_split_identifiers(false).with_skip_code_spans(false),
        ] {
            let words = tokenizer.tokenize(source, 0);
            let mut previous_end = 0usize;

            for word in &words {
                let span = word.span();

                assert!(span.start <= span.end, "{span:?} runs backwards");
                assert!(span.end <= source.len(), "{span:?} runs past the end");
                assert_eq!(
                    source.get(span.start..span.end),
                    Some(word.text()),
                    "{span:?} does not slice to the word it reported"
                );
                assert!(span.start >= previous_end, "{span:?} overlaps the word before it");

                previous_end = span.end;
            }

            let extended_source = with_non_ascii_word(source);
            let extended = tokenizer.tokenize(&extended_source, 0);
            assert_eq!(extended.get(..words.len()), Some(&*words), "an appended word changed earlier words");
            assert_eq!(
                extended.get(words.len()..),
                Some(
                    &[Word::new(
                        "naïve",
                        Span::new(extended_source.len() - "naïve".len(), extended_source.len())
                    )][..]
                ),
                "an appended word was not found exactly once"
            );

            let found: Vec<(&str, Span)> = tokenizer
                .tokenize(&letter_runs, 0)
                .iter()
                .map(|word| (word.text(), word.span()))
                .collect();
            assert_eq!(found, lowercase_runs(&letter_runs), "{letter_runs:?}");
        }
    });
}

/// `source` followed by a non-ASCII word that cannot join its last word.
///
/// When the last whitespace chunk holds words, the new word follows it after an em dash, so a
/// chunk read as ASCII is reread through the Unicode path. A chunk skipped whole as not prose
/// stays skipped with anything appended to it, so the new word follows a space instead. A closing
/// backtick also starts a chunk when code spans are skipped, so a last chunk holding one may end
/// in a part that is not prose even when the whole is, and the new word follows a space there too.
fn with_non_ascii_word(source: &str) -> String {
    let last_chunk = source.rsplit(char::is_whitespace).next().unwrap_or_default();
    let separator = if last_chunk.contains('`') || Tokenizer::new().with_skip_code_spans(false).tokenize(last_chunk, 0).is_empty() {
        " "
    } else {
        "\u{2014}"
    };
    format!("{source}{separator}naïve")
}

/// Text of lowercase letter runs and non-joining separators, chosen byte by byte from `data`.
fn letter_runs(data: &[u8]) -> String {
    data.iter()
        .map(|&byte| {
            let index = usize::from(byte);
            if index % 4 == 0 {
                SEPARATORS[index / 4 % SEPARATORS.len()]
            } else {
                char::from(b'a' + byte % 26)
            }
        })
        .collect()
}

/// Every maximal run of ASCII lowercase letters in `text`, with its byte range.
fn lowercase_runs(text: &str) -> Vec<(&str, Span)> {
    let mut runs = Vec::new();
    let mut start = None;

    for (offset, character) in text.char_indices().chain([(text.len(), ' ')]) {
        match (start, character.is_ascii_lowercase()) {
            (None, true) => start = Some(offset),
            (Some(first), false) => {
                runs.push((&text[first..offset], Span::new(first, offset)));
                start = None;
            }
            _ => {}
        }
    }

    runs
}
