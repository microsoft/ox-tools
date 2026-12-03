// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! This crate is an internal implementation detail of
//! [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron). It contains the word- and
//! document-level checking engine: dictionaries, tokenization, spelling policy, suppressions,
//! and suggestions.
//!
//! Do not depend on it directly. Its API may change incompatibly without notice; it is published
//! only so that `cargo-spellotron` can be installed through crates.io.

#![doc(hidden)]
#![forbid(
    unsafe_code,
    reason = "the engine composes safe text-processing crates and needs no raw memory access"
)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

extern crate alloc;

mod builder;
mod casefold;
mod checker;
mod corpus;
mod diagnostic;
mod dictionary;
mod document;
mod error;
mod misspelling;
mod options;
mod policy;
mod tokenizer;
mod verdict;
mod word;
mod word_checker;
mod word_error;
mod wordlist;

pub use builder::CheckerBuilder;
#[doc(inline)]
pub use cargo_spellotron_extract::{Language, Segment, SegmentKind, Suppressions, extract_into};
#[doc(inline)]
pub use cargo_spellotron_text::{Span, edits};
pub use checker::{CheckScratch, Checker, check_with_word_checker, check_with_word_checker_into, check_with_word_checker_segments_into};
pub use corpus::{Corpus, CorpusIter};
pub use diagnostic::Diagnostic;
pub use dictionary::{Dictionary, Inheritance};
pub use document::Document;
pub use error::Error;
pub use misspelling::{Misspelling, SpellingReason};
pub use options::CheckOptions;
pub use policy::{Policy, PolicyBuilder};
pub use tokenizer::Tokenizer;
pub use verdict::Verdict;
pub use word::Word;
pub use word_checker::WordChecker;
#[cfg(all(loom, feature = "loom"))]
#[doc(hidden)]
pub use word_checker::run_loom_models;
pub use word_error::WordError;
pub use wordlist::{WordList, WordListIter};

/// The package versions of this engine and of the extraction and text crates it builds on.
///
/// These crates decide what a check reports and are released independently, so persistent caches
/// key on all three to separate a release of any one of them.
pub const ANALYSIS_VERSIONS: [&str; 3] = [
    env!("CARGO_PKG_VERSION"),
    cargo_spellotron_extract::VERSION,
    cargo_spellotron_text::VERSION,
];
