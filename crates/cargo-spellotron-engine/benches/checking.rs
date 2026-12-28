// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What checking costs, and where.
//!
//! The three noisy cases exist to separate two very different costs. Looking a word up is a hash
//! lookup and an affix walk; *suggesting* a correction is a search over the whole dictionary, and
//! is orders of magnitude dearer. A benchmark that only measured clean text would report that the
//! tool is fast and would move whenever the wrong thing changed.
//!
//! `noisy_repeated` is the run this project actually cares about: the first run against a project
//! that has no word list yet, where the same few unknown words -- a product name, an abbreviation,
//! an author's surname -- recur in file after file.

use core::fmt::Write as _;

use cargo_spellotron_engine::{Dictionary, Policy, WordChecker};
use divan::{Bencher, black_box};

/// The words the generated dictionary knows.
const STEMS: &[&str] = &[
    "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "parser", "reads", "file", "word", "spelled", "check", "text", "line",
    "comment", "string", "language", "document",
];

/// A dictionary large enough that suggesting against it costs something.
fn dictionary() -> Dictionary {
    let mut dic = String::from("0\n");

    for stem in STEMS {
        let _ignored = writeln!(dic, "{stem}");
    }

    // Enough filler that the suggester has a real search space rather than a handful of stems.
    for index in 0..4000_u32 {
        let _ignored = writeln!(dic, "filler{index}");
    }

    Dictionary::new("SET UTF-8\n", &dic).expect("the generated dictionary loads")
}

fn checker() -> WordChecker {
    WordChecker::new(dictionary(), Policy::new())
}

/// Text every word of which the dictionary knows.
fn clean(lines: usize) -> String {
    "the quick brown fox jumps over the lazy dog\n".repeat(lines)
}

/// Text whose unknown words are all different, so nothing can be reused between them.
///
/// The suffixes are letters rather than digits: the default policy skips words containing a digit,
/// and a benchmark whose noisy words are all skipped measures nothing.
fn noisy_distinct(lines: usize) -> String {
    let mut text = String::new();

    for index in 0..lines {
        let suffix: String = [
            b'a' + u8::try_from(index % 26).unwrap_or(0),
            b'a' + u8::try_from(index / 26 % 26).unwrap_or(0),
        ]
        .iter()
        .map(|&byte| char::from(byte))
        .collect();

        let _ignored = writeln!(text, "the quick brwon{suffix} fox jumsp{suffix} over the dog");
    }

    text
}

/// Text whose unknown words are the same few, over and over.
fn noisy_repeated(lines: usize) -> String {
    "the quick brwon fox jumsp over the lazy dpg\n".repeat(lines)
}

#[divan::bench]
fn check_clean(bencher: Bencher<'_, '_>) {
    let checker = checker();
    let text = clean(200);

    bencher.bench(|| checker.check(black_box(&text)).len());
}

#[divan::bench]
fn check_noisy_distinct(bencher: Bencher<'_, '_>) {
    let checker = checker();
    let text = noisy_distinct(200);

    bencher.bench(|| checker.check(black_box(&text)).len());
}

#[divan::bench]
fn check_noisy_repeated(bencher: Bencher<'_, '_>) {
    let checker = checker();
    let text = noisy_repeated(200);

    bencher.bench(|| checker.check(black_box(&text)).len());
}

/// The same noisy text, with suggestions turned off.
///
/// The gap between this and `check_noisy_repeated` is the whole cost of suggesting, and is what
/// says whether any work spent on suggestions is worth doing at all.
#[divan::bench]
fn check_noisy_repeated_without_suggestions(bencher: Bencher<'_, '_>) {
    let checker = WordChecker::new(dictionary(), Policy::builder().maximum_suggestions(0).build());
    let text = noisy_repeated(200);

    bencher.bench(|| checker.check(black_box(&text)).len());
}

fn main() {
    divan::main();
}
