// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Directive scanning must terminate on any input, withdraw nothing past its end, and withdraw
//! exactly the word a directive written around it names, over exactly the scope it claims.

use core::time::Duration;

use bolero::check;
use cargo_spellotron_extract::Suppressions;

/// How far one way of writing a directive reaches.
struct Scope {
    /// The directive's marker.
    marker: &'static str,

    /// Written after the named word to close the scope, if it needs closing.
    closing: &'static str,

    /// Whether the named word is withdrawn before the marker on the directive's own line.
    own_line: bool,

    /// Whether the named word is withdrawn on the line after the directive.
    next_line: bool,

    /// Whether the named word is withdrawn everywhere in the document.
    file: bool,
}

const SCOPES: [Scope; 5] = [
    Scope {
        marker: "spellotron:ignore",
        closing: "",
        own_line: true,
        next_line: false,
        file: false,
    },
    Scope {
        marker: "spellotron:ignore-line",
        closing: "",
        own_line: true,
        next_line: false,
        file: false,
    },
    Scope {
        marker: "spellotron:ignore-next-line",
        closing: "",
        own_line: false,
        next_line: true,
        file: false,
    },
    Scope {
        marker: "spellotron:ignore-start",
        closing: " spellotron:ignore-end",
        own_line: true,
        next_line: false,
        file: false,
    },
    Scope {
        marker: "spellotron:ignore-file",
        closing: "",
        own_line: true,
        next_line: true,
        file: true,
    },
];

fn main() {
    check!().with_test_time(Duration::MAX).with_iterations(0).for_each(|data: &[u8]| {
        let Ok(source) = str::from_utf8(data) else {
            return;
        };
        let word = word_from(data);
        let suppressions = Suppressions::scan(source);

        for end in [source.len(), source.len().saturating_add(1), usize::MAX] {
            assert!(
                !suppressions.suppresses(end, &word),
                "{source:?} withdraws {word:?} at {end}, past its end"
            );
        }

        if !source.contains("spellotron:ignore") {
            assert!(suppressions.is_empty(), "{source:?} holds no directive");
        }

        // Without a colon the filler cannot hold a directive, so everything the document withdraws
        // comes from the one directive written around the word.
        let filler = source.replace(':', " ");
        for scope in &SCOPES {
            names_exactly_one_word(&filler, &word, scope);
        }
    });
}

/// Checks that a directive naming `word`, written after `filler`, withdraws `word` over exactly
/// its scope, and withdraws no other word outside its own tail.
fn names_exactly_one_word(filler: &str, word: &str, scope: &Scope) {
    let other = format!("{word}q");
    let shouted = word.to_uppercase();
    let directive_line = format!("{word} {other} {} {word}{}\n", scope.marker, scope.closing);
    let next_line = format!("{shouted} {other}\n");
    let document = format!("{filler}\n{directive_line}{next_line}{word}\n");
    let suppressions = Suppressions::scan(&document);
    let context = format!("{document:?} with {:?}", scope.marker);

    let on_directive_line = filler.len() + 1;
    let other_on_directive_line = on_directive_line + word.len() + 1;
    let marker = other_on_directive_line + other.len() + 1;
    let on_next_line = on_directive_line + directive_line.len();
    let other_on_next_line = on_next_line + shouted.len() + 1;
    let after = on_next_line + next_line.len();

    for offset in [marker, marker + scope.marker.len(), on_next_line - 1] {
        assert!(
            suppressions.suppresses(offset, &other),
            "{context}: the directive's tail at {offset} is checked"
        );
    }

    assert_eq!(
        suppressions.suppresses(on_directive_line, word),
        scope.own_line,
        "{context}: the named word on the directive's line"
    );
    assert!(
        !suppressions.suppresses(other_on_directive_line, &other),
        "{context}: an unnamed word before the directive is withdrawn"
    );
    assert_eq!(
        suppressions.suppresses(on_next_line, &shouted),
        scope.next_line,
        "{context}: the named word, capitalized, on the next line"
    );
    assert!(
        !suppressions.suppresses(other_on_next_line, &other),
        "{context}: an unnamed word on the next line is withdrawn"
    );
    assert_eq!(
        suppressions.suppresses(after, word),
        scope.file,
        "{context}: the line after the next"
    );

    for (offset, _) in filler.char_indices().chain([(filler.len(), '\n')]) {
        assert_eq!(
            suppressions.suppresses(offset, word),
            scope.file,
            "{context}: the filler at {offset}"
        );
    }

    for end in [document.len(), usize::MAX] {
        assert!(!suppressions.suppresses(end, word), "{context}: {word:?} is withdrawn past the end");
    }
}

/// A lowercase word spelled from `data`, so every input also checks a different directive.
fn word_from(data: &[u8]) -> String {
    let word: String = data.iter().take(16).map(|&byte| char::from(b'a' + byte % 26)).collect();
    if word.is_empty() { String::from("word") } else { word }
}
