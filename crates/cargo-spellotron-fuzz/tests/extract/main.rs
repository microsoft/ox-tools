// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Extraction must terminate and produce in-bounds spans, for every language, on any input, and
//! must find a comment that plainly holds a word.

use core::time::Duration;

use bolero::check;
use cargo_spellotron_extract::{Language, extract_into};

fn main() {
    check!().with_test_time(Duration::MAX).with_iterations(0).for_each(|data: &[u8]| {
        let Ok(source) = str::from_utf8(data) else {
            return;
        };
        let mut segments = Vec::new();
        let word = word_from(data);

        for &(language, _extensions) in Language::ALL {
            segments.clear();
            extract_into(language, source, &mut segments);

            let mut previous_end = 0usize;

            for segment in &segments {
                let span = segment.span();

                assert!(span.start <= span.end, "{language:?}: {span:?} runs backwards");
                assert!(span.end <= source.len(), "{language:?}: {span:?} runs past the end");
                assert!(
                    source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                    "{language:?}: {span:?} is not on a character boundary"
                );
                assert!(span.start >= previous_end, "{language:?}: {span:?} overlaps the segment before it");
                previous_end = span.end;

                assert!(
                    segment.text(source).is_some(),
                    "{language:?}: {span:?} does not slice the source it came from"
                );
            }

            let with_newline = format!("{source}\n");
            let mut extended = Vec::new();
            extract_into(language, &with_newline, &mut extended);
            assert_eq!(extended, segments, "{language:?}: a trailing newline changed the segments");

            let comment = language
                .line_directive(&word)
                .expect("every supported language has a comment form or is prose");
            segments.clear();
            extract_into(language, &comment, &mut segments);
            assert!(
                segments
                    .iter()
                    .any(|segment| segment.text(&comment).is_some_and(|text| text.contains(&word))),
                "{language:?}: {comment:?} yields no segment holding {word:?}"
            );
        }
    });
}

/// A lowercase word spelled from `data`, so every input also checks a different comment.
fn word_from(data: &[u8]) -> String {
    let word: String = data.iter().take(16).map(|&byte| char::from(b'a' + byte % 26)).collect();
    if word.is_empty() { String::from("word") } else { word }
}
